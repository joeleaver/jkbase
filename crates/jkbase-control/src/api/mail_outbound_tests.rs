//! Outbound API: the approval flow is admin-only and invisible to tenants, owner routes are
//! owner-scoped, and pauses show in the status.

use super::*;
use crate::auth::Tenant;
use crate::logstore::LogStore;
use crate::store::{Project, ProjectState, Store, SuppressionReason};
use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use jkbase_common::mail_edge::Stream;
use std::sync::Arc;

fn tenant(id: &str) -> Extension<Tenant> {
    Extension(Tenant {
        id: id.into(),
        email: format!("{id}@example.com"),
        password_hash: None,
        created_at: 0,
    })
}

/// Project `a` of t1 and `b` of t2; admin token `adm`.
fn state(tag: &str) -> Arc<AppState> {
    let base = std::env::temp_dir().join(format!("jkbase-mailout-{tag}-{}", std::process::id()));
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
    }
    let mut st = AppState::new(
        store,
        LogStore::new(base.join("logs")),
        base.join("hosting"),
    );
    st.admin_token = Some("adm".into());
    Arc::new(st)
}

fn admin() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("x-admin-token", "adm".parse().unwrap());
    h
}

async fn json(r: Response) -> (StatusCode, serde_json::Value) {
    let status = r.status();
    let body = to_bytes(r.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    )
}

fn note(n: &str) -> Json<OutboundRequestBody> {
    Json(OutboundRequestBody { note: n.into() })
}

#[tokio::test]
async fn request_approve_and_status() {
    let st = state("flow");
    let (s, _) =
        json(get_mail_outbound(State(st.clone()), tenant("t1"), Path("a".into())).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "nothing requested yet");
    let (s, v) = json(
        request_mail_outbound(
            State(st.clone()),
            tenant("t1"),
            Path("a".into()),
            note("receipts"),
        )
        .await,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], "requested");
    assert_eq!(v["request_note"], "receipts");

    // Without the admin token, approval is a 404 like any missing project.
    let (s, _) = json(
        admin_approve_mail_outbound(State(st.clone()), Path("a".into()), HeaderMap::new()).await,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(!st.store.mail_outbound_approved("a").unwrap());
    // Approving what nobody asked for is refused.
    let (s, _) =
        json(admin_approve_mail_outbound(State(st.clone()), Path("b".into()), admin()).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (s, v) =
        json(admin_approve_mail_outbound(State(st.clone()), Path("a".into()), admin()).await).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], "approved");
    assert_eq!(v["streams"][0]["stream"], "transactional");
    assert_eq!(
        v["streams"][0]["daily_cap"],
        crate::mail::policy::DEFAULT_DAILY_CAP
    );
    assert_eq!(v["platform_paused"], false);

    // A later request keeps the approval.
    let (_, v) = json(
        request_mail_outbound(State(st.clone()), tenant("t1"), Path("a".into()), note("x")).await,
    )
    .await;
    assert_eq!(v["state"], "approved");
}

#[tokio::test]
async fn owner_routes_are_owner_scoped() {
    let st = state("scope");
    json(request_mail_outbound(State(st.clone()), tenant("t1"), Path("a".into()), note("")).await)
        .await;
    let (s, _) =
        json(get_mail_outbound(State(st.clone()), tenant("t2"), Path("a".into())).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = json(
        request_mail_outbound(State(st.clone()), tenant("t2"), Path("a".into()), note("")).await,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let q = Query(LogQuery {
        limit: None,
        failed: false,
    });
    let (s, _) =
        json(list_mail_log(State(st.clone()), tenant("t2"), Path("a".into()), q).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) =
        json(list_mail_suppressions(State(st.clone()), tenant("t2"), Path("a".into())).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = json(
        remove_mail_suppression(
            State(st.clone()),
            tenant("t2"),
            Path(("a".into(), "x@example.com".into())),
        )
        .await,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // Admin listings are invisible to a tenant.
    let (s, _) = json(admin_list_mail_outbound(State(st.clone()), HeaderMap::new()).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, v) = json(admin_list_mail_outbound(State(st.clone()), admin()).await).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn pauses_show_in_the_status() {
    let st = state("pause");
    json(request_mail_outbound(State(st.clone()), tenant("t1"), Path("a".into()), note("")).await)
        .await;
    json(admin_approve_mail_outbound(State(st.clone()), Path("a".into()), admin()).await).await;
    let body = || {
        Json(PauseBody {
            stream: Some(Stream::Transactional),
            note: "looks off".into(),
        })
    };
    let (s, _) = json(
        admin_pause_mail_outbound(
            State(st.clone()),
            Path("a".into()),
            HeaderMap::new(),
            body(),
        )
        .await,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (_, v) =
        json(admin_pause_mail_outbound(State(st.clone()), Path("a".into()), admin(), body()).await)
            .await;
    assert_eq!(v["streams"][0]["paused"]["cause"], "admin");
    assert_eq!(v["streams"][0]["paused"]["note"], "looks off");
    let (_, v) = json(
        admin_unpause_mail_outbound(State(st.clone()), Path("a".into()), admin(), body()).await,
    )
    .await;
    assert!(v["streams"][0]["paused"].is_null());

    let g = |p| {
        Json(GlobalPauseBody {
            paused: p,
            note: String::new(),
        })
    };
    let (s, _) =
        json(admin_global_mail_pause(State(st.clone()), HeaderMap::new(), g(true)).await).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(
        st.store
            .get_global_mail_outbound()
            .unwrap()
            .paused
            .is_none()
    );
    json(admin_global_mail_pause(State(st.clone()), admin(), g(true)).await).await;
    let (_, v) =
        json(get_mail_outbound(State(st.clone()), tenant("t1"), Path("a".into())).await).await;
    assert_eq!(v["platform_paused"], true);
}

/// The owner lifts a bounce but gets 403 for a complaint, which stays; the admin route is invisible
/// without the admin token, even to the owner, and lifts the complaint with it.
#[tokio::test]
async fn owners_lift_bounces_and_admins_lift_complaints() {
    let st = state("lift");
    json(request_mail_outbound(State(st.clone()), tenant("t1"), Path("a".into()), note("")).await)
        .await;
    let path = |who: &str| Path(("a".to_string(), who.to_string()));
    st.store
        .put_test_suppression("a", "b@d.example", SuppressionReason::HardBounce);
    st.store
        .put_test_suppression("a", "c@d.example", SuppressionReason::Complaint);

    let own = async |who: &str| {
        json(remove_mail_suppression(State(st.clone()), tenant("t1"), path(who)).await).await
    };
    assert_eq!(own("b@d.example").await.0, StatusCode::NO_CONTENT);
    assert_eq!(own("b@d.example").await.0, StatusCode::NOT_FOUND);
    let (s, v) = own("c@d.example").await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(v["error"].as_str().unwrap().contains("operator"), "{v}");

    let lift = async |h: HeaderMap| {
        json(admin_lift_mail_suppression(State(st.clone()), path("c@d.example"), h).await).await
    };
    assert_eq!(lift(HeaderMap::new()).await.0, StatusCode::NOT_FOUND);
    assert_eq!(st.store.list_mail_suppressions("a").unwrap().len(), 1);
    let (s, v) = lift(admin()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["reason"], "complaint");
    assert!(st.store.list_mail_suppressions("a").unwrap().is_empty());
    assert_eq!(lift(admin()).await.0, StatusCode::NOT_FOUND);
}
