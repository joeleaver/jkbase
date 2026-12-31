//! Mail API handlers: tenant isolation, verify against the tenant's CNAMEs, and the cascade from
//! custom-domain removal.

use super::*;
use crate::auth::Tenant;
use crate::logstore::LogStore;
use crate::mail::dkim::Selector;
use crate::store::{DomainKind, DomainRecord, DomainStatus, Project, ProjectState, Store};
use axum::body::to_bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn tenant(id: &str) -> Extension<Tenant> {
    Extension(Tenant {
        id: id.into(),
        email: format!("{id}@example.com"),
        password_hash: None,
        created_at: 0,
    })
}

type Cnames = Arc<Mutex<HashMap<String, String>>>;

/// State with project `a` (tenant t1, custom domain a.example.com active) and project `b` (t2).
/// CNAME lookups answer from the returned map.
fn state(tag: &str) -> (Arc<AppState>, Cnames) {
    let base = std::env::temp_dir().join(format!("jkbase-mailapi-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("hosting")).unwrap();
    let store = Store::open(&base.join("db.redb")).unwrap();
    for (p, t) in [("a", "t1"), ("b", "t2")] {
        store
            .create_project(&Project {
                id: p.into(),
                name: p.into(),
                tenant_id: Some(t.into()),
                current_version: None,
                state: ProjectState::Stopped,
                vm_ip: None,
                domains: vec![],
                generation: None,
            })
            .unwrap();
        store.approve_mail(p, "", 0).unwrap();
    }
    store
        .claim_domain(&DomainRecord {
            host: "a.example.com".into(),
            project_id: "a".into(),
            tenant_id: "t1".into(),
            site: None,
            kind: DomainKind::Custom,
            status: DomainStatus::Active,
            token: String::new(),
            created_at: 0,
            acme_delegation: None,
        })
        .unwrap();
    let cnames: Cnames = Arc::default();
    let mut st = AppState::new(store, LogStore::new(base.join("logs")), base.join("hosting"));
    let map = cnames.clone();
    st.dns_lookup = Arc::new(move |name: String, rtype: &'static str| {
        let map = map.clone();
        Box::pin(async move {
            Ok(match rtype {
                "CNAME" => map.lock().unwrap().get(&name).cloned().into_iter().collect(),
                _ => vec![],
            })
        })
    });
    (Arc::new(st), cnames)
}

async fn json(r: Response) -> (StatusCode, serde_json::Value) {
    let status = r.status();
    let body = to_bytes(r.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
}

fn path2(a: &str, b: &str) -> Path<(String, String)> {
    Path((a.into(), b.into()))
}

async fn add(st: &Arc<AppState>, t: &str, p: &str, d: &str) -> (StatusCode, serde_json::Value) {
    json(add_mail_domain(State(st.clone()), tenant(t), HeaderMap::new(), Path(p.into()), Json(AddMailDomainRequest { domain: d.into() })).await).await
}

#[tokio::test]
async fn other_tenants_see_nothing_and_touch_nothing() {
    let (st, _) = state("iso");
    let (s, body) = add(&st, "t1", "a", "A.Example.com.").await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert_eq!(body["status"], "pending");
    let records = body["records"].as_array().unwrap();
    assert_eq!(records.iter().filter(|r| r["required"] == true).count(), 3);
    assert!(records.iter().all(|r| r["name"].as_str().unwrap().ends_with("a.example.com")));

    // t2 naming t1's project, or adding t1's domain to its own project.
    assert_eq!(add(&st, "t2", "a", "a.example.com").await.0, StatusCode::NOT_FOUND);
    assert_eq!(add(&st, "t2", "b", "a.example.com").await.0, StatusCode::BAD_REQUEST);
    let r = list_mail_domains(State(st.clone()), tenant("t2"), HeaderMap::new(), Path("a".into())).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    for r in [
        remove_mail_domain(State(st.clone()), tenant("t2"), path2("a", "a.example.com")).await,
        verify_mail_domain(State(st.clone()), tenant("t2"), HeaderMap::new(), path2("a", "a.example.com")).await,
        rotate_mail_dkim(State(st.clone()), tenant("t2"), path2("a", "a.example.com")).await,
        // Right tenant, wrong project.
        remove_mail_domain(State(st.clone()), tenant("t2"), path2("b", "a.example.com")).await,
    ] {
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
    assert!(st.store.get_mail_domain("a.example.com").unwrap().is_some());

    // Platform names are never mail domains, whoever claims them.
    assert_eq!(add(&st, "t1", "a", "x.jkbase.app").await.0, StatusCode::BAD_REQUEST);

    // Mail keys: t2 can't create, list or revoke on t1's project.
    let r = create_mail_key(State(st.clone()), tenant("t1"), Path("a".into()), Json(mail_keys::CreateMailKeyRequest { label: "web".into() })).await;
    let (s, k) = json(r.into_response()).await;
    assert_eq!(s, StatusCode::CREATED);
    assert!(k["secret"].as_str().unwrap().starts_with("jkmk_"));
    let key_id = k["key_id"].as_str().unwrap().to_string();
    let r = create_mail_key(State(st.clone()), tenant("t2"), Path("a".into()), Json(mail_keys::CreateMailKeyRequest { label: String::new() })).await;
    assert_eq!(r.into_response().status(), StatusCode::NOT_FOUND);
    assert_eq!(list_mail_keys(State(st.clone()), tenant("t2"), Path("a".into())).await.into_response().status(), StatusCode::NOT_FOUND);
    assert_eq!(revoke_mail_key(State(st.clone()), tenant("t2"), path2("b", &key_id)).await.into_response().status(), StatusCode::NOT_FOUND);
    let (_, list) = json(list_mail_keys(State(st.clone()), tenant("t1"), Path("a".into())).await.into_response()).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert!(list[0].get("secret").is_none(), "secrets are never listed");
    let r = create_mail_key(State(st.clone()), tenant("t1"), Path("a".into()), Json(mail_keys::CreateMailKeyRequest { label: "bad\nlabel".into() })).await;
    assert_eq!(r.into_response().status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn verify_needs_every_cname_then_mints_jk1_once() {
    let (st, cnames) = state("verify");
    let (_, body) = add(&st, "t1", "a", "a.example.com").await;
    let required: Vec<(String, String)> = body["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["required"] == true)
        .map(|r| (r["name"].as_str().unwrap().to_string(), r["value"].as_str().unwrap().to_string()))
        .collect();
    for (_, v) in &required {
        assert!(v.ends_with(".m.jkbase.app"), "{v}");
    }
    // Two of three present: still pending, nothing minted.
    for (n, v) in &required[..2] {
        cnames.lock().unwrap().insert(n.clone(), v.clone());
    }
    let (s, v) = json(verify_mail_domain(State(st.clone()), tenant("t1"), HeaderMap::new(), path2("a", "a.example.com")).await).await;
    assert_eq!((s, v["status"].as_str()), (StatusCode::OK, Some("pending")));
    let md = st.store.get_mail_domain("a.example.com").unwrap().unwrap();
    assert!(st.store.get_dkim_state(&md.dom_id).unwrap().is_none());

    let (n, val) = &required[2];
    cnames.lock().unwrap().insert(n.clone(), val.clone());
    let (_, v) = json(verify_mail_domain(State(st.clone()), tenant("t1"), HeaderMap::new(), path2("a", "a.example.com")).await).await;
    assert_eq!(v["status"], "verified");
    let dkim = st.store.get_dkim_state(&md.dom_id).unwrap().unwrap();
    assert_eq!(dkim.active.selector, Selector::Jk1);
    // Re-verify reports, never re-keys.
    json(verify_mail_domain(State(st.clone()), tenant("t1"), HeaderMap::new(), path2("a", "a.example.com")).await).await;
    let again = st.store.get_dkim_state(&md.dom_id).unwrap().unwrap();
    assert_eq!(again.active.public_spki_b64, dkim.active.public_spki_b64);

    // Rotation: accepted once, then busy; the response never carries key material.
    let (s, r) = json(rotate_mail_dkim(State(st.clone()), tenant("t1"), path2("a", "a.example.com")).await).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{r}");
    assert_eq!(r["dkim"]["pending"]["selector"], "jk2");
    assert!(!r.to_string().contains(&dkim.active.private_pkcs8_b64[..40]));
    let s = rotate_mail_dkim(State(st.clone()), tenant("t1"), path2("a", "a.example.com")).await.status();
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test]
async fn removing_the_custom_domain_removes_its_mail_domain() {
    let (st, _) = state("cascade");
    add(&st, "t1", "a", "a.example.com").await;
    let r = domains::remove_domain(State(st.clone()), tenant("t1"), path2("a", "a.example.com")).await.into_response();
    assert!(r.status().is_success(), "{}", r.status());
    assert!(st.store.get_mail_domain("a.example.com").unwrap().is_none());
}
