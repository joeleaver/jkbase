//! Switching mailboxes off, deleting their mail, and a project's deletion that asks about it, as
//! they are served.

use super::mail_outbound_tests::{json, tenant};
use super::mailbox_access_tests::with_jo;
use super::mailboxes_tests::{call, ready};
use super::*;
use crate::store::PlaneState;
use serde_json::{Value, json as j};
use tower::ServiceExt;

const PLANE: &str = "/projects/a/mail/plane";
const OFF: &str = "/projects/a/mail/plane/disable";
const ALL: &str = "/projects/a/mail/mailboxes";

#[tokio::test]
async fn off_ends_the_sessions_at_once_and_on_brings_the_mailbox_back() {
    let (st, servers) = with_jo("mbx-disable").await;
    let t1 = |m, p, b| call(&st, "t1", m, p, b);
    let (s, v) = t1("POST", OFF, j!({})).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("off")));
    assert_eq!(*servers.closed.lock().unwrap(), ["a"]);
    let (s, v) = t1("POST", OFF, j!({})).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("off")));
    assert_eq!(servers.closed.lock().unwrap().len(), 1, "nothing to end");
    let (s, v) = t1("POST", PLANE, j!({})).await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &j!("starting")));
    assert_eq!(t1("GET", ALL, j!({})).await.1.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn mail_is_deleted_only_while_off_and_by_the_projects_name() {
    let (st, _) = with_jo("mbx-delete").await;
    let t1 = |m, p, b| call(&st, "t1", m, p, b);
    let sure = || j!({"confirm": "a"});
    let (s, v) = t1("DELETE", PLANE, sure()).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("disable"), "{v}");
    t1("POST", OFF, j!({})).await;
    for no in [j!({}), j!({"confirm": "b"}), j!({"confirm": "A"})] {
        assert_eq!(t1("DELETE", PLANE, no).await.0, StatusCode::BAD_REQUEST);
    }
    let theirs = call(&st, "t2", "DELETE", PLANE, sure()).await.0;
    assert_eq!(theirs, StatusCode::NOT_FOUND);
    assert_eq!(call(&st, "t2", "POST", OFF, j!({})).await.0, theirs);
    assert_eq!(t1("GET", ALL, j!({})).await.1.as_array().unwrap().len(), 1);

    assert_eq!(t1("DELETE", PLANE, sure()).await.0, StatusCode::NO_CONTENT);
    assert_eq!(t1("DELETE", PLANE, sure()).await.0, StatusCode::NOT_FOUND);
    assert_eq!(t1("POST", OFF, j!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(t1("GET", PLANE, j!({})).await.0, StatusCode::NOT_FOUND);
    assert!(st.store.get_project("a").unwrap().is_some());
}

/// The server's own switch stops giving, never taking away.
#[tokio::test]
async fn both_work_while_the_server_has_mailboxes_off() {
    let st = ready("mbx-disable-off", false);
    let room = u64::from(jkbase_common::mailbox::MAIL_VM_SHARE_MIB);
    st.store.enable_mailboxes("a", "t1", room, 1).unwrap();
    let t1 = |m, p, b| call(&st, "t1", m, p, b);
    assert_eq!(t1("POST", OFF, j!({})).await.0, StatusCode::OK);
    let gone = t1("DELETE", PLANE, j!({"confirm": "a"})).await.0;
    assert_eq!(gone, StatusCode::NO_CONTENT);
}

async fn delete_project(st: &Arc<AppState>, query: &str) -> (StatusCode, Value) {
    let app = Router::new()
        .route("/projects/{id}", delete(super::projects::delete_project))
        .layer(tenant("t1"))
        .with_state(st.clone());
    let req = axum::http::Request::delete(format!("/projects/a{query}"))
        .body(axum::body::Body::empty())
        .unwrap();
    json(app.oneshot(req).await.unwrap()).await
}

/// What a command line from before this sends has no word about mail in it, and it shows `error`.
#[tokio::test]
async fn a_project_with_mailboxes_isnt_deleted_unasked() {
    let (st, _) = with_jo("mbx-project").await;
    for query in ["", "?delete_mailboxes=false"] {
        let (s, v) = delete_project(&st, query).await;
        assert_eq!(s, StatusCode::CONFLICT);
        assert_eq!(
            (&v["code"], &v["mailboxes"]),
            (&j!("has_mailboxes"), &j!(1))
        );
        let error = v["error"].as_str().unwrap();
        for word in ["nothing was deleted", "1 mailbox,", "--delete-mailboxes"] {
            assert!(error.contains(word), "{error}");
        }
    }
    let plane = st.store.mailbox_plane("a").unwrap().unwrap();
    assert_eq!(plane.state, PlaneState::On);
    let (s, _) = delete_project(&st, "?delete_mailboxes=true").await;
    assert!(s.is_success(), "{s}");
    assert!(st.store.get_project("a").unwrap().is_none());
    assert_eq!(st.store.mail_vms_to_remove().unwrap().len(), 1);
}
