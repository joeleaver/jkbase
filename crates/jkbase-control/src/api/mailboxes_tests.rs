//! Mailbox API: owner-scoped, admin routes invisible without the token, nothing new while the
//! switch is off, and answers that say nothing of another customer.

use super::mail_outbound_tests::{admin, json, state, tenant};
use super::mailboxes::*;
use super::*;
use crate::store::test_support::{by, mail_sender};
use serde_json::{Value, json as j};
use tower::ServiceExt;

/// `state`, with a verified mail domain each and mailboxes on or off.
fn ready(tag: &str, on: bool) -> Arc<AppState> {
    let mut st = Arc::into_inner(state(tag)).unwrap();
    st.mailboxes = on;
    for (p, t) in [("a", "t1"), ("b", "t2")] {
        mail_sender(&st.store, p, t, &format!("{p}.example"), false, 1);
    }
    Arc::new(st)
}

/// A tenant's request, by the routes as they are served.
async fn call(
    st: &Arc<AppState>,
    who: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let app = routes().layer(tenant(who)).with_state(st.clone());
    let req = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    json(app.oneshot(req).await.unwrap()).await
}

const PLANE: &str = "/projects/a/mail/plane";
const ALL: &str = "/projects/a/mail/mailboxes";
const JO: &str = "/projects/a/mail/mailboxes/jo@a.example";

#[tokio::test]
async fn a_mailbox_from_first_to_last() {
    let st = ready("mbx-flow", true);
    let t1 = |m, p, b| call(&st, "t1", m, p, b);
    assert_eq!(t1("GET", PLANE, j!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(t1("GET", ALL, j!({})).await.0, StatusCode::NOT_FOUND);
    let (s, v) = t1("POST", PLANE, j!({})).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("starting")));
    assert!(v.get("mbx_id").is_none(), "the VM's name is the operator's");
    let (s, v) = t1("POST", ALL, j!({"address": "jo@a.example"})).await;
    assert_eq!((s, &v["pending"]), (StatusCode::OK, &j!(true)));
    let c = j!({"add_aliases": ["x@a.example"], "suspended": true});
    let (s, v) = t1("PATCH", JO, c).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("suspended")));
    // A misspelt field is not a change that went well.
    let (s, _) = t1("PATCH", JO, j!({"quota": 5})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let long = j!({"add_aliases": ["x".repeat(64 * 1024)]});
    let app = routes().layer(tenant("t1")).with_state(st.clone());
    let req = axum::http::Request::patch(JO)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(long.to_string()))
        .unwrap();
    let s = app.oneshot(req).await.unwrap().status();
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    let (s, v) = t1("DELETE", JO, j!({})).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("deleted")));
    assert!(v["purge_unix"].is_u64());
    let restore = format!("{JO}/restore");
    let (s, v) = t1("POST", &restore, j!({})).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("suspended")));
    let (_, v) = t1("GET", ALL, j!({})).await;
    assert_eq!(v.as_array().unwrap().len(), 1);
    let (_, v) = t1("GET", "/projects/a/mail/changes?limit=2", j!({})).await;
    assert_eq!(
        (&v[0]["what"], &v[1]["what"]),
        (&j!("restore"), &j!("delete"))
    );
    assert_eq!(v.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn while_it_is_off_nothing_new_but_reading_and_deleting() {
    let st = ready("mbx-off", false);
    let t1 = |m, p, b| call(&st, "t1", m, p, b);
    let off = StatusCode::SERVICE_UNAVAILABLE;
    assert_eq!(t1("POST", PLANE, j!({})).await.0, off);
    // Made while it was on, by a newer build.
    st.store.enable_mailboxes("a", "t1", 1).unwrap();
    let jo = st.store.add_mailbox("a", by("t1"), "jo@a.example", None, 1);
    jo.unwrap().unwrap();
    assert_eq!(
        t1("POST", ALL, j!({"address": "al@a.example"})).await.0,
        off
    );
    assert_eq!(t1("PATCH", JO, j!({})).await.0, off);
    assert_eq!(t1("GET", PLANE, j!({})).await.0, StatusCode::OK);
    assert_eq!(t1("GET", ALL, j!({})).await.1[0]["address"], "jo@a.example");
    assert_eq!(t1("DELETE", JO, j!({})).await.0, StatusCode::OK);
    assert_eq!(t1("POST", &format!("{JO}/restore"), j!({})).await.0, off);
    // Not to somebody else's question, which gets the usual answer.
    assert_eq!(
        call(&st, "t2", "POST", PLANE, j!({})).await.0,
        StatusCode::NOT_FOUND
    );
    // This build can't do it yet, and says so to the check before each start too.
    assert!(!jkbase_common::needs::SERVER_CAPABILITIES.contains(&jkbase_common::needs::MAILBOXES));
}

#[tokio::test]
async fn another_customer_gets_the_same_404_everywhere() {
    let st = ready("mbx-iso", true);
    st.store.enable_mailboxes("a", "t1", 1).unwrap();
    st.store.enable_mailboxes("b", "t2", 1).unwrap();
    let add = |p, t, a| st.store.add_mailbox(p, by(t), a, None, 1).unwrap().unwrap();
    let before = add("a", "t1", "jo@a.example");
    add("b", "t2", "jo@b.example");
    let restore = format!("{JO}/restore");
    for (m, p, b) in [
        ("GET", PLANE, j!({})),
        ("POST", PLANE, j!({})),
        ("GET", ALL, j!({})),
        ("POST", ALL, j!({"address": "x@a.example"})),
        ("PATCH", JO, j!({"suspended": true})),
        ("DELETE", JO, j!({})),
        ("POST", restore.as_str(), j!({})),
        ("GET", "/projects/a/mail/changes", j!({})),
    ] {
        let (s, theirs) = call(&st, "t2", m, p, b.clone()).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{m} {p}");
        let nobodys = p.replace("/a/", "/nobody/");
        let (s, none) = call(&st, "t2", m, &nobodys, b).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let as_a = none["error"].to_string().replace("nobody", "a");
        assert_eq!(theirs["error"].to_string(), as_a, "{m} {p}");
    }
    assert_eq!(st.store.list_mailboxes("a").unwrap(), Some(vec![before]));
    // An address on another's domain, taken or free, and on nobody's: the same words.
    let mut said = std::collections::HashSet::new();
    for a in ["jo@b.example", "free@b.example", "jo@c.example"] {
        let (s, v) = call(&st, "t1", "POST", ALL, j!({"address": a})).await;
        assert_eq!(s, StatusCode::CONFLICT);
        let e = v["error"].as_str().unwrap();
        said.insert(e.replace("b.example", "_").replace("c.example", "_"));
    }
    assert_eq!(said.len(), 1, "{said:?}");
}

#[tokio::test]
async fn without_the_operators_approval() {
    let st = ready("mbx-appr", true);
    st.store.revoke_mail("a", "", 1).unwrap();
    let (s, _) = call(&st, "t1", "POST", PLANE, j!({})).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_operators_routes() {
    let st = ready("mbx-admin", true);
    st.store.enable_mailboxes("a", "t1", 1).unwrap();
    let limits = |h, id: &str, n| {
        let b = Json(MailboxLimitsBody { max_mailboxes: n });
        admin_set_mailbox_limits(State(st.clone()), h, Path(id.into()), b)
    };
    let none = axum::http::HeaderMap::new;
    let list = |h| admin_list_planes(State(st.clone()), h);
    assert_eq!(list(none()).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(limits(none(), "a", 3).await.status(), StatusCode::NOT_FOUND);
    let (s, v) = json(limits(admin(), "a", 3).await).await;
    assert_eq!((s, &v["max_mailboxes"]), (StatusCode::OK, &j!(3)));
    for n in [0, Store::MAX_MAILBOXES_CEILING + 1] {
        assert_eq!(
            limits(admin(), "a", n).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        limits(admin(), "b", 3).await.status(),
        StatusCode::NOT_FOUND
    );
    let (_, v) = json(list(admin()).await).await;
    assert_eq!(
        (&v[0]["project_id"], &v[0]["mailboxes"]),
        (&j!("a"), &j!(0))
    );
    assert_eq!(v.as_array().unwrap().len(), 1);
}

/// Deleting the project takes its mailboxes, says so by the plane's own id, and leaves the others'.
#[tokio::test]
async fn deleting_the_project_deletes_its_mailboxes() {
    let st = ready("mbx-del", true);
    st.store.enable_mailboxes("a", "t1", 1).unwrap();
    st.store.enable_mailboxes("b", "t2", 1).unwrap();
    let id = st.store.mailbox_plane("a").unwrap().unwrap().mbx_id;
    let app = Router::new()
        .route("/projects/{id}", delete(super::projects::delete_project))
        .layer(tenant("t1"))
        .with_state(st.clone());
    let req = axum::http::Request::delete("/projects/a")
        .body(axum::body::Body::empty())
        .unwrap();
    assert!(app.oneshot(req).await.unwrap().status().is_success());
    let left = st.store.list_mailbox_planes().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].project_id, "b");
    assert!(st.store.mailbox_purged(&id, "any").unwrap());
}

/// The API as it is served has these routes, and lets the console's PATCH through.
#[tokio::test]
async fn they_are_served_behind_the_sign_in() {
    let st = ready("mbx-served", true);
    let send = |method: &str, path: &str| {
        let req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("origin", "https://console.p.example")
            .header("access-control-request-method", "PATCH")
            .body(axum::body::Body::empty())
            .unwrap();
        router(st.clone(), "p.example".into()).oneshot(req)
    };
    for (m, p) in [("GET", PLANE), ("POST", ALL), ("PATCH", JO), ("DELETE", JO)] {
        let s = send(m, p).await.unwrap().status();
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {p}");
    }
    let r = send("OPTIONS", JO).await.unwrap();
    let allowed = r.headers()["access-control-allow-methods"]
        .to_str()
        .unwrap();
    assert!(allowed.contains("PATCH"), "{allowed}");
}
