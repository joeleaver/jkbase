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

pub(super) fn tenant(id: &str) -> Extension<Tenant> {
    Extension(Tenant {
        id: id.into(),
        email: format!("{id}@example.com"),
        password_hash: None,
        created_at: 0,
    })
}

/// Project `a` of t1 and `b` of t2; admin token `adm`.
pub(super) fn state(tag: &str) -> Arc<AppState> {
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

pub(super) fn admin() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("x-admin-token", "adm".parse().unwrap());
    h
}

pub(super) async fn json(r: Response) -> (StatusCode, serde_json::Value) {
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
    // MB2: outbound can't be approved before the project is approved for mail.
    let (s, v) =
        json(admin_approve_mail_outbound(State(st.clone()), Path("a".into()), admin()).await).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(!st.store.mail_outbound_approved("a").unwrap());
    st.store.approve_mail("a", "", 1).unwrap();

    let (s, v) =
        json(admin_approve_mail_outbound(State(st.clone()), Path("a".into()), admin()).await).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["state"], "approved");
    assert_eq!(v["mail_approved"], true);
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

/// The owner's log says why a message waits, without a word about the platform, and is written only
/// when that changes; a finished message waits for nothing.
#[tokio::test]
async fn the_log_says_why_a_message_waits() {
    use crate::store::{AuthorizeCtx, test_support::mail_sender};
    use jkbase_common::mail_edge::AuthorizeResponse;
    let st = state("waiting");
    let store = &st.store;
    let secret = mail_sender(store, "a", "t1", "a.example", true, 1);
    let req = serde_json::json!({"key_secret": secret, "stream": "transactional",
        "from": "hi@a.example", "recipients": ["x@d.example"], "size": 10});
    let ctx = AuthorizeCtx {
        now: 1,
        mail_suffix: "m.jkbase.test",
        web_host: "",
        mailto: false,
        host_id: "",
        gateway: None,
        burst: &mut |_| true,
    };
    let req = serde_json::from_value(req).unwrap();
    let AuthorizeResponse::Authorized(sent) = store.authorize_mail_send(&req, ctx).unwrap() else {
        panic!("refused");
    };
    let id = sent.send_id;
    let waiting = |t: u64| {
        store.check_mail_send(&id, "m.jkbase.test", t).unwrap();
        let q = Query(LogQuery {
            limit: None,
            failed: false,
        });
        let r = list_mail_log(State(st.clone()), tenant("t1"), Path("a".into()), q);
        async { json(r.await).await.1[0]["waiting"].clone() }
    };
    assert!(waiting(5).await.is_null());
    store
        .set_global_mail_pause(true, "SES trouble", 10)
        .unwrap();
    let held = serde_json::json!({"reason": "sending is paused", "since_unix": 10});
    assert_eq!(waiting(10).await, held);
    assert_eq!(waiting(400).await, held, "the same wait, not a new one");
    store.set_global_mail_pause(false, "", 500).unwrap();
    store
        .pause_mail_outbound("a", None, "note to self", 500)
        .unwrap();
    let why = waiting(500).await["reason"].clone();
    assert_eq!(
        why,
        "outbound mail is paused for this project by the operator"
    );
    store.unpause_mail_outbound("a", None, 600).unwrap();
    assert!(waiting(600).await.is_null());
    store.pause_mail_outbound("a", None, "", 700).unwrap();
    assert!(!waiting(700).await.is_null());
    store.fail_mail_send(&id, None, "expired", 800).unwrap();
    assert!(waiting(800).await.is_null());
}

#[test]
fn every_stream_can_be_paused_by_name() {
    let body = |j: &str| serde_json::from_str::<PauseBody>(j).map(|b| b.stream);
    let asked = |s: &str| body(&format!(r#"{{"stream":"{s}","note":""}}"#));
    assert_eq!(asked("marketing").unwrap(), Some(Stream::Marketing));
    assert_eq!(asked("transactional").unwrap(), Some(Stream::Transactional));
    assert_eq!(body(r#"{"stream":null}"#).unwrap(), None);
    assert_eq!(body("{}").unwrap(), None);
    assert_eq!(asked("personal").unwrap(), Some(Stream::Personal));
    assert!(asked("bulk").is_err());
}

/// Letters are paused and shown only where a project has mailboxes: without, their pause would be a
/// row that a build from before the stream can't read. A pause that is there can always be lifted,
/// and only by the admin.
#[tokio::test]
async fn personal_is_paused_where_there_are_mailboxes() {
    for (build, plane) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut st = Arc::into_inner(state(&format!("personal-{build}-{plane}"))).unwrap();
        st.mailboxes = build;
        let st = Arc::new(st);
        crate::store::test_support::mail_sender(&st.store, "a", "t1", "a.example", true, 1);
        if plane {
            let r = st.store.enable_mailboxes("a", "t1", 1 << 20, 1).unwrap();
            assert!(matches!(r, crate::store::PlaneEnable::Enabled(_)), "{r:?}");
        }
        let body = || {
            Json(PauseBody {
                stream: Some(Stream::Personal),
                note: "looks off".into(),
            })
        };
        let pause = async |st: &Arc<AppState>, h: HeaderMap| {
            let r = admin_pause_mail_outbound(State(st.clone()), Path("a".into()), h, body());
            json(r.await).await
        };
        let unpause = async |st: &Arc<AppState>, h: HeaderMap| {
            let r = admin_unpause_mail_outbound(State(st.clone()), Path("a".into()), h, body());
            json(r.await).await
        };
        assert_eq!(pause(&st, HeaderMap::new()).await.0, StatusCode::NOT_FOUND);
        let (s, v) = pause(&st, admin()).await;
        let row = st.store.get_mail_outbound("a").unwrap().unwrap();
        let paused = row.stream_paused.contains_key(&Stream::Personal);
        assert_eq!(paused, build && plane);
        if !paused {
            assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
            let r = get_mail_outbound(State(st.clone()), tenant("t1"), Path("a".into()));
            let (_, v) = json(r.await).await;
            assert_eq!(v["streams"].as_array().unwrap().len(), 2, "{v}");
            continue;
        }
        assert_eq!(v["streams"][2]["stream"], "personal");
        assert_eq!(v["streams"][2]["paused"]["cause"], "admin");
        assert!(v["streams"][0]["paused"].is_null());
        // The same store under a build without mailboxes.
        let mut off = AppState::new(
            st.store.clone(),
            LogStore::new(std::env::temp_dir()),
            std::env::temp_dir(),
        );
        off.admin_token = Some("adm".into());
        let off = Arc::new(off);
        assert_eq!(
            unpause(&off, HeaderMap::new()).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(unpause(&off, admin()).await.0, StatusCode::OK);
        let row = st.store.get_mail_outbound("a").unwrap().unwrap();
        assert!(row.stream_paused.is_empty());
    }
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

/// Through the real router: the lift route needs a login and the admin token, and an address with
/// an escaped `/` arrives whole.
#[tokio::test]
async fn the_lift_route_is_wired_and_takes_an_escaped_address() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let st = state("lift-route");
    json(request_mail_outbound(State(st.clone()), tenant("t1"), Path("a".into()), note("")).await)
        .await;
    let Extension(t1) = tenant("t1");
    st.store.create_tenant(&t1).unwrap();
    let token = crate::auth::generate_token();
    st.store
        .save_api_token(&crate::auth::ApiToken {
            id: "tok".into(),
            tenant_id: t1.id.clone(),
            name: "test".into(),
            token_hash: crate::auth::hash_token(&token).unwrap(),
            created_at: 0,
        })
        .unwrap();
    st.store
        .put_test_suppression("a", "x/y@d.example", SuppressionReason::Complaint);

    let app = router(st.clone(), "jkbase.test".into());
    let call = async |auth: Option<&str>, admin: bool| {
        let mut r = Request::post("/projects/a/mail/suppressions/x%2Fy@d.example/lift");
        if let Some(t) = auth {
            r = r.header("authorization", format!("Bearer {t}"));
        }
        if admin {
            r = r.header("x-admin-token", "adm");
        }
        let req = r.body(Body::empty()).unwrap();
        json(app.clone().oneshot(req).await.unwrap()).await.0
    };
    assert_eq!(call(None, true).await, StatusCode::UNAUTHORIZED);
    assert_eq!(call(Some(&token), false).await, StatusCode::NOT_FOUND);
    assert_eq!(st.store.list_mail_suppressions("a").unwrap().len(), 1);
    assert_eq!(call(Some(&token), true).await, StatusCode::OK);
    assert!(st.store.list_mail_suppressions("a").unwrap().is_empty());
}
