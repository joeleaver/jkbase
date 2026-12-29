//! The platform's own domain over the API: an operator alone gives and takes it back, and no
//! ordinary call reaches it, its holder's included.

use super::mail_outbound_tests::{admin, json, state, tenant};
use super::*;
use serde_json::{Value, json as j};
use tower::ServiceExt;

const APEX: &str = "jkbase.app";
const GRANT: &str = "/admin/mail/platform-domain";

fn ready(tag: &str) -> Arc<AppState> {
    let mut st = Arc::into_inner(state(tag)).unwrap();
    st.mailboxes = true;
    let file = std::env::temp_dir().join(format!("jkbase-pmd-{tag}-{}", std::process::id()));
    st.needs_file = Some(file);
    for p in ["a", "b"] {
        st.store.approve_mail(p, "", 1).unwrap();
    }
    Arc::new(st)
}

/// By the routes as they are served, all of the API's.
async fn call(
    st: &Arc<AppState>,
    who: &str,
    headers: HeaderMap,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let app = Router::new()
        .route("/projects", post(projects::create_project))
        .route("/projects/{id}/domains", post(domains::add_domain))
        .route(
            "/projects/{id}/domains/{domain}",
            delete(domains::remove_domain).post(domains::verify_domain),
        )
        .route("/projects/{id}/mail/domains", post(mail::add_mail_domain))
        .route(
            "/projects/{id}/mail/domains/{domain}",
            delete(mail::remove_mail_domain).post(mail::verify_mail_domain),
        )
        .merge(mail_platform_domain::routes())
        .merge(mailboxes::routes())
        .layer(tenant(who))
        .with_state(st.clone());
    let mut req = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    req.headers_mut().extend(headers);
    json(app.oneshot(req).await.unwrap()).await
}

async fn grant(st: &Arc<AppState>, project: &str) -> (StatusCode, Value) {
    let body = j!({ "project": project });
    call(st, "op", admin(), "POST", GRANT, body).await
}

#[tokio::test]
async fn an_operator_gives_shows_and_takes_back() {
    let st = ready("pmd-admin");
    for (m, p) in [
        ("GET", GRANT),
        ("POST", GRANT),
        ("DELETE", "/admin/mail/platform-domain/a"),
    ] {
        let mut wrong = HeaderMap::new();
        wrong.insert("x-admin-token", "nope".parse().unwrap());
        for h in [HeaderMap::new(), wrong] {
            let (s, _) = call(&st, "t1", h, m, p, j!({"project": "a"})).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{m} {p}");
        }
    }
    assert!(st.store.get_domain(APEX).unwrap().is_none());
    let show = || call(&st, "op", admin(), "GET", GRANT, j!({}));
    assert_eq!(show().await.0, StatusCode::NOT_FOUND);
    assert_eq!(grant(&st, "nobody").await.0, StatusCode::NOT_FOUND);

    let (s, v) = grant(&st, "a").await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!((&v["project_id"], &v["tenant_id"]), (&j!("a"), &j!("t1")));
    assert_eq!((&v["domain"], &v["status"]), (&j!(APEX), &j!("pending")));
    let records = v["records"].as_array().unwrap();
    let find = |t: &str, n: &str| {
        let r = records.iter().find(|r| r["type"] == t && r["name"] == n);
        r.unwrap()["value"].as_str().unwrap().to_string()
    };
    assert_eq!(find("MX", APEX), "10 mx.jkbase.app");
    assert_eq!(
        find("TXT", "_dmarc.jkbase.app"),
        "v=DMARC1; p=none; sp=none"
    );
    let dom_id = st.store.get_mail_domain(APEX).unwrap().unwrap().dom_id;
    assert_eq!(
        find("CNAME", "bounce.jkbase.app"),
        format!("{dom_id}.bounce.m.jkbase.app")
    );
    for sel in ["jk1", "jk2"] {
        let name = format!("{sel}._domainkey.jkbase.app");
        assert!(find("CNAME", &name).starts_with(&format!("{sel}.{dom_id}.")));
    }

    assert_eq!(grant(&st, "a").await.0, StatusCode::OK);
    assert_eq!(grant(&st, "b").await.0, StatusCode::CONFLICT);
    assert_eq!(show().await.1["project_id"], "a");
    let take = |p: &str| {
        let path = format!("{GRANT}/{p}");
        let st = st.clone();
        async move { call(&st, "op", admin(), "DELETE", &path, j!({})).await.0 }
    };
    assert_eq!(take("b").await, StatusCode::CONFLICT);
    assert_eq!(take("a").await, StatusCode::NO_CONTENT);
    assert_eq!(grant(&st, "b").await.0, StatusCode::CREATED);
}

/// The one that is upgraded before the customers' is marked in the operator's list.
#[tokio::test]
async fn the_operators_list_says_whose_mail_is_the_platforms() {
    let st = ready("pmd-own");
    let room = 2 * jkbase_common::mailbox::MAIL_VM_SHARE_MIB as u64;
    for (p, t) in [("a", "t1"), ("b", "t2")] {
        st.store.enable_mailboxes(p, t, room, 1).unwrap();
    }
    let own = async || {
        let all = mailboxes::admin_list_planes(State(st.clone()), admin()).await;
        let (_, all) = json(all).await;
        [0, 1].map(|n| all[n]["platform_own"].as_bool().unwrap())
    };
    assert_eq!(own().await, [false, false]);
    assert_eq!(grant(&st, "b").await.0, StatusCode::CREATED);
    assert_eq!(own().await, [false, true]);
}

#[tokio::test]
async fn no_grant_without_the_list_of_needs_or_in_our_own_mail_zone() {
    let mut st = Arc::into_inner(ready("pmd-needs")).unwrap();
    st.needs_file = None;
    let mut st = Arc::new(st);
    assert_eq!(grant(&st, "a").await.0, StatusCode::SERVICE_UNAVAILABLE);
    for d in ["m.jkbase.app", "x.m.jkbase.app", "localhost"] {
        let mut inner = Arc::into_inner(st).unwrap();
        inner.needs_file = Some(std::env::temp_dir().join("jkbase-pmd-unused"));
        inner.platform_domain = d.into();
        st = Arc::new(inner);
        assert_eq!(grant(&st, "a").await.0, StatusCode::BAD_REQUEST, "{d}");
    }
    assert!(st.store.needs().unwrap().is_empty());
}

/// Before the grant, by its holder and by somebody else: no ordinary call takes, proves, shows or
/// removes the domain, in any spelling.
#[tokio::test]
async fn ordinary_calls_never_reach_it() {
    let st = ready("pmd-ordinary");
    let t = |who: &'static str, m, p: String, b| {
        let st = st.clone();
        async move { call(&st, who, HeaderMap::new(), m, &p, b).await }
    };
    let mut refusals = std::collections::BTreeSet::new();
    for granted in [false, true] {
        if granted {
            assert_eq!(grant(&st, "a").await.0, StatusCode::CREATED);
        }
        for (who, p) in [("t1", "a"), ("t2", "b")] {
            for d in [
                "jkbase.app",
                "JKBase.App.",
                " jkbase.app",
                "*.jkbase.app",
                "x.y.jkbase.app",
                "bounce.jkbase.app",
                "postmaster",
                "autodiscover",
                "files",
                "Signed.jkbase.app.",
                "a.files.jkbase.app",
                "*.files.jkbase.app",
            ] {
                let url = format!("/projects/{p}/domains");
                let (s, v) = t(who, "POST", url, j!({"domain": d})).await;
                assert!(s.is_client_error(), "{d}: {s} {v}");
            }
            for name in ["files", "Signed", "mail"] {
                let (s, v) = t(who, "POST", "/projects".into(), j!({"name": name})).await;
                assert_eq!(s, StatusCode::CONFLICT, "{name}: {v}");
            }
            for d in ["jkbase.app", "JKBASE.APP.", "docs.jkbase.app", "app"] {
                let url = format!("/projects/{p}/mail/domains");
                let (s, v) = t(who, "POST", url, j!({"domain": d})).await;
                assert_eq!(s, StatusCode::BAD_REQUEST, "{d}: {v}");
            }
            for d in ["jkbase.app", "JKBase.app."] {
                for url in [
                    format!("/projects/{p}/domains/{d}"),
                    format!("/projects/{p}/mail/domains/{d}"),
                ] {
                    let (s, v) = t(who, "DELETE", url, j!({})).await;
                    assert_eq!(s, StatusCode::CONFLICT);
                    // The same words for its holder: they say nothing of who that is.
                    let e = v["error"].as_str().unwrap().to_string();
                    assert!(e.contains("operator"), "{e}");
                    refusals.insert(e);
                }
                let (s, _) = t(who, "POST", format!("/projects/{p}/domains/{d}"), j!({})).await;
                assert_eq!(s, StatusCode::NOT_FOUND, "nothing to prove");
            }
        }
    }
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    let holder = st.store.platform_mail_holder(APEX).unwrap().unwrap();
    assert_eq!(holder.project_id, "a");
    // Not in the cache a restart rebuilds domains from.
    domain_routing::refresh_domain_cache(&st, "a").unwrap();
    assert!(
        st.store
            .get_project("a")
            .unwrap()
            .unwrap()
            .domains
            .is_empty()
    );
    assert!(st.store.list_all_domains().unwrap().is_empty());
}

/// A platform's domain may be below one a customer owns. An app sends from below its mail domain, so
/// that one can't be a mail domain, though everything else about it is in order.
#[tokio::test]
async fn nor_is_a_domain_above_it_a_mail_domain() {
    let mut st = Arc::into_inner(ready("pmd-above")).unwrap();
    st.platform_domain = "Apps.Example.com".into();
    let st = Arc::new(st);
    for host in ["example.com", "other.example.com"] {
        let row = DomainRecord {
            host: host.into(),
            project_id: "a".into(),
            tenant_id: "t1".into(),
            site: None,
            kind: DomainKind::Custom,
            status: DomainStatus::Active,
            token: String::new(),
            created_at: 0,
            acme_delegation: None,
        };
        assert!(st.store.claim_domain(&row).unwrap());
    }
    let add = |d: &str| {
        let (st, b) = (st.clone(), j!({ "domain": d }));
        let url = "/projects/a/mail/domains";
        async move { call(&st, "t1", HeaderMap::new(), "POST", url, b).await }
    };
    let (s, v) = add("example.com").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let e = v["error"].as_str().unwrap();
    assert!(e.contains("can't be a mail domain"), "{e}");
    assert!(st.store.get_mail_domain("example.com").unwrap().is_none());
    assert_eq!(add("other.example.com").await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn deleting_the_project_takes_the_row_and_the_keys() {
    let st = ready("pmd-delete");
    assert_eq!(grant(&st, "a").await.0, StatusCode::CREATED);
    project_delete::purge_control_state(&st, "b").await.unwrap();
    assert!(st.store.platform_mail_holder(APEX).unwrap().is_some());
    st.store.tombstone_project("a").unwrap();
    let reaped = project_delete::finish_project_delete(&st, "a").await;
    assert_eq!(reaped, project_delete::Reaped::Wholly);
    assert!(st.store.get_domain(APEX).unwrap().is_none());
    assert!(st.store.get_mail_domain(APEX).unwrap().is_none());
}

/// The operator's token, sent along with an owner's call, gives the official names; alone it opens
/// nobody's mailboxes.
#[tokio::test]
async fn official_names_need_the_token() {
    use crate::mail::dkim::{DkimKey, Selector};
    let st = ready("pmd-official");
    grant(&st, "a").await;
    let md = st.store.get_mail_domain(APEX).unwrap().unwrap();
    let key = DkimKey {
        selector: Selector::Jk1,
        private_pkcs8_b64: "priv".into(),
        public_spki_b64: "pub".into(),
        created_unix: 1,
    };
    st.store.verify_mail_domain(&md, key, 1).unwrap();
    st.store.enable_mailboxes("a", "t1", 1 << 20, 1).unwrap();
    let (file, need) = (
        st.needs_file.as_ref().unwrap(),
        jkbase_common::needs::MAILBOXES,
    );
    st.store.add_need(file, &need, 1).unwrap();
    let all = "/projects/a/mail/mailboxes";
    let jo = "/projects/a/mail/mailboxes/jo@jkbase.app";
    let add = |a: &str| j!({ "address": a });
    let plain = HeaderMap::new;
    let (s, v) = call(&st, "t1", plain(), "POST", all, add("jo@jkbase.app")).await;
    assert_eq!((s, &v["aliases"]), (StatusCode::OK, &j!([])));
    let (s, _) = call(&st, "t1", plain(), "POST", all, add("admin@jkbase.app")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let plus = || j!({"add_aliases": ["postmaster@jkbase.app"]});
    let (s, _) = call(&st, "t1", plain(), "PATCH", jo, plus()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(&st, "t2", admin(), "PATCH", jo, plus()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, v) = call(&st, "t1", admin(), "PATCH", jo, plus()).await;
    assert_eq!(
        (s, &v["aliases"]),
        (StatusCode::OK, &j!(["postmaster@jkbase.app"]))
    );
}
