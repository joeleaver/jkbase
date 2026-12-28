//! Who is told what of a restore, and who may drop its queue.

use super::super::mail_outbound_tests::{json, tenant};
use super::super::mailboxes_tests::{call, ready};
use super::*;
use crate::store::CancelledLetter;
use jkbase_common::storage::StorageInUse;
use serde_json::{Value, json as j};
use tower::ServiceExt;

const ROOM: u64 = 2 * jkbase_common::mailbox::MAIL_VM_SHARE_MIB as u64;
const OWNERS: &str = "/projects/a/mail/restore";
const OPERATORS: &str = "/admin/mail/planes/a/restore";
const DROP: &str = "/admin/mail/planes/a/restore/drop-queue";
const AT: u64 = 7_000_000;

/// The keeper's part is the store's word.
struct Restores(Store);

#[async_trait::async_trait]
impl MailRestores for Restores {
    async fn drop_queue(&self, id: &str, at: u64, by: &str) -> anyhow::Result<QueueDrop> {
        self.0.drop_restored_queue(id, at, by, 50)
    }
}

/// `a` in the hold of a restore, a letter cancelled and a mailbox made again.
fn held(tag: &str) -> Arc<AppState> {
    let mut st = Arc::into_inner(ready(tag, true)).unwrap();
    st.admin_token = Some("adm".into());
    let s = &st.store;
    s.enable_mailboxes("a", "t1", ROOM, 1).unwrap();
    let by = crate::store::test_support::by("t1");
    let free = StorageInUse::default();
    let jo = s.add_mailbox("a", by, "jo@a.example", None, free, 1);
    let jo = jo.unwrap().unwrap();
    let plane = s.mailbox_plane("a").unwrap().unwrap();
    s.hold_restored_mail("a", &plane.mbx_id, AT, 5, 6).unwrap();
    let seen = s.mailbox_plane("a").unwrap().unwrap();
    let letter = CancelledLetter {
        id: "q1".into(),
        to: vec!["x@else.example".into()],
        from: Some("jo@a.example".into()),
        queued_unix: Some(4),
        ..Default::default()
    };
    s.list_cancelled_mail(&seen, &[letter], 8).unwrap().unwrap();
    let ids = [jo.id, "mb-gone".into()];
    s.list_remade_mailboxes(&seen, &ids).unwrap().unwrap();
    let restores = Restores(st.store.clone());
    assert!(st.mail_restores.set(Arc::new(restores)).is_ok());
    Arc::new(st)
}

fn fail(st: &AppState) {
    let seen = st.store.mailbox_plane("a").unwrap().unwrap();
    let noted = st.store.note_restore_failure(&seen, "its VM said no", 9);
    noted.unwrap().unwrap();
}

async fn admin(st: &Arc<AppState>, token: &str, m: &str, p: &str, b: Value) -> (StatusCode, Value) {
    let app = super::super::mailboxes::routes().layer(tenant("ops"));
    let req = axum::http::Request::builder()
        .method(m)
        .uri(p)
        .header("content-type", "application/json")
        .header("x-admin-token", token)
        .body(axum::body::Body::from(b.to_string()))
        .unwrap();
    json(app.with_state(st.clone()).oneshot(req).await.unwrap()).await
}

#[tokio::test]
async fn the_owner_is_told_and_nobody_else() {
    let st = held("restored-owner");
    fail(&st);
    let (s, v) = call(&st, "t1", "GET", OWNERS, j!({})).await;
    let r = &v["restore"];
    assert_eq!((s, &r["restoring"]), (StatusCode::OK, &j!(true)), "{v}");
    let letter = j!({"from": "jo@a.example", "to": ["x@else.example"], "to_more": 0,
        "queued_unix": 4, "cancelled_unix": 8});
    assert_eq!(r["cancelled"], j!([letter]));
    assert_eq!(
        (&r["remade"], &r["remade_more"]),
        (&j!(["jo@a.example"]), &j!(1))
    );
    assert!(
        !v.to_string().contains("said no"),
        "why is the operator's: {v}"
    );
    let (_, plane) = call(&st, "t1", "GET", "/projects/a/mail/plane", j!({})).await;
    assert_eq!(plane["restoring"], true);
    assert_eq!(r["stopped"], false);
    st.store.revoke_mail("a", "", 9).unwrap();
    let (_, v) = call(&st, "t1", "GET", OWNERS, j!({})).await;
    let r = &v["restore"];
    assert_eq!((&r["restoring"], &r["stopped"]), (&j!(true), &j!(true)));

    let (s, v) = call(&st, "t2", "GET", OWNERS, j!({})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(!v.to_string().contains("else.example"), "{v}");
    for (m, p) in [("GET", OPERATORS), ("POST", DROP)] {
        let (s, v) = call(&st, "t1", m, p, j!({"restored_at": AT})).await;
        assert_eq!((s, v), (StatusCode::NOT_FOUND, Value::Null), "{p}");
    }
    let held = st.store.mailbox_plane("a").unwrap().unwrap();
    assert_eq!(held.restore.unwrap().queue_dropped, None);
    st.store.enable_mailboxes("b", "t2", ROOM, 1).unwrap();
    let (_, v) = call(&st, "t2", "GET", "/projects/b/mail/restore", j!({})).await;
    assert_eq!(v, j!({"restore": null}));
}

#[tokio::test]
async fn the_operator_drops_the_queue_of_the_restore_that_failed() {
    let st = held("restored-drop");
    let ask = |at: u64| admin(&st, "adm", "POST", DROP, j!({"restored_at": at}));
    assert_eq!(ask(AT).await.0, StatusCode::CONFLICT, "nothing failed");
    fail(&st);
    assert_eq!(ask(AT + 1).await.0, StatusCode::CONFLICT, "another one");
    assert_eq!(
        admin(&st, "no", "POST", DROP, j!({"restored_at": AT}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (_, all) = admin(&st, "adm", "GET", "/admin/mail/planes", j!({})).await;
    let failed = j!({"why": "its VM said no", "first_unix": 9, "last_unix": 9, "times": 1});
    assert_eq!(all[0]["restore_unfinished"]["failure"], failed);

    let (s, v) = ask(AT).await;
    let by = j!({"by": "ops@example.com", "asked_unix": 50});
    assert_eq!(
        (s, &v["restore"]["operator"]["queue_dropped"]),
        (StatusCode::OK, &by),
        "{v}"
    );
    assert_eq!(ask(AT).await.0, StatusCode::OK, "again");
    // The owner hears that and when, and not which operator.
    let (_, v) = call(&st, "t1", "GET", OWNERS, j!({})).await;
    assert_eq!(v["restore"]["queue_dropped_unix"], 50);
    assert!(!v.to_string().contains("ops@"), "{v}");

    // It stays to be read once all is through, and nothing more is dropped.
    let seen = st.store.mailbox_plane("a").unwrap().unwrap();
    st.store.mail_restore_through(&seen, 60).unwrap().unwrap();
    assert_eq!(ask(AT).await.0, StatusCode::CONFLICT);
    let (_, v) = call(&st, "t1", "GET", OWNERS, j!({})).await;
    assert_eq!(v["restore"]["cancelled"].as_array().unwrap().len(), 1);
    assert_eq!(
        (&v["restore"]["restoring"], &v["restore"]["through_unix"]),
        (&j!(false), &j!(60))
    );
}
