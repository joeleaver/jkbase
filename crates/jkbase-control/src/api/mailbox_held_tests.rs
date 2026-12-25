//! The API of mail that waits: the owner's only, and off with the switch but for looking and deleting.

use super::mailboxes_tests::{call, ready};
use super::*;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, AcceptedReport, InboundReserveResponse, MailboxTarget,
};
use serde_json::json as j;

const HELD: &str = "/projects/a/mail/held";

/// Project `a` with `jo@a.example`, and a letter for it that was held at the first try.
async fn with_letter(tag: &str) -> (Arc<AppState>, String) {
    let st = ready(tag, true);
    let made = call(&st, "t1", "POST", "/projects/a/mail/plane", j!({})).await;
    assert_eq!(made.0, StatusCode::OK);
    let body = j!({ "address": "jo@a.example" });
    let made = call(&st, "t1", "POST", "/projects/a/mail/mailboxes", body).await;
    assert_eq!(made.0, StatusCode::OK, "{}", made.1);
    let to = MailboxTarget {
        mbx_id: st.store.mailbox_plane("a").unwrap().unwrap().mbx_id,
        mailbox_id: st.store.list_mailboxes("a").unwrap().unwrap()[0].id.clone(),
    };
    // Its VM knows it.
    let m = &st.store.list_mailboxes("a").unwrap().unwrap()[0];
    let known = st.store.mailbox_applied(&to.mbx_id, &m.id, m.revision, "7");
    assert!(known.unwrap());
    let now = crate::auth::timestamp();
    let report = AcceptedReport {
        in_id: "in_01".into(),
        recipients: vec![AcceptedRecipient {
            project_id: "a".into(),
            recipient: "jo@a.example".into(),
            mailbox: Some(to.clone()),
        }],
        envelope_from: "x@evil.example".into(),
        remote_ip: "192.0.2.1".into(),
        size: 10,
        received_unix: now,
    };
    let reserved = st
        .store
        .reserve_mailbox_inbound("in_01", &report.recipients, Some(10), now)
        .unwrap();
    assert_eq!(reserved, Some(InboundReserveResponse::Reserved));
    assert!(
        st.store
            .record_mailbox_inbound_accepted(&report, now)
            .unwrap()
    );
    st.store
        .hold_mailbox_copy(&to, "in_01", crate::store::HeldWhy::NoRoom, false, now)
        .unwrap();
    (st, format!("{}.in_01", to.mailbox_id))
}

#[tokio::test]
async fn the_owner_lists_asks_again_and_deletes() {
    let (st, id) = with_letter("held-flow").await;
    let (s, v) = call(&st, "t1", "GET", HELD, j!({})).await;
    assert_eq!(s, StatusCode::OK);
    let l = &v["letters"][0];
    assert_eq!((&l["id"], &l["why"]), (&j!(id), &j!("no_room")));
    assert_eq!(l["from"], "x@evil.example");
    assert_eq!(v["next"], j!(null));
    let ids = j!({ "ids": [id] });
    // Another customer finds neither the project nor, by the ids, the letter.
    for (method, path) in [
        ("GET", HELD.to_string()),
        ("POST", format!("{HELD}/deliver")),
        ("POST", format!("{HELD}/delete")),
    ] {
        let r = call(&st, "t2", method, &path, ids.clone()).await;
        assert_eq!(r.0, StatusCode::NOT_FOUND, "{method} {path}");
    }
    let nobody = format!("{HELD}?mailbox=no@a.example");
    assert_eq!(
        call(&st, "t1", "GET", &nobody, j!({})).await.0,
        StatusCode::NOT_FOUND
    );
    let act = |what: &str, body| {
        let (st, path) = (st.clone(), format!("{HELD}/{what}"));
        async move { call(&st, "t1", "POST", &path, body).await }
    };
    let none = act("delete", j!({ "ids": [] })).await;
    assert_eq!(none.0, StatusCode::BAD_REQUEST);
    let many = vec!["x"; 201];
    let many = act("delete", j!({ "ids": many })).await;
    assert_eq!(many.0, StatusCode::BAD_REQUEST);
    assert_eq!(act("deliver", ids.clone()).await.1["done"], 1);
    assert_eq!(act("delete", ids.clone()).await.1["done"], 1);
    assert_eq!(act("delete", ids).await.1["done"], 0);
    let (_, log) = call(&st, "t1", "GET", "/projects/a/mail/changes?limit=2", j!({})).await;
    let what: Vec<_> = (0..2).map(|i| (&log[i]["what"], &log[i]["who"])).collect();
    assert_eq!(
        what,
        [
            (&j!("mail_deleted"), &j!("t1")),
            (&j!("mail_retry"), &j!("t1"))
        ]
    );
}

#[tokio::test]
async fn while_mailboxes_are_off_nothing_is_delivered() {
    let (st, id) = with_letter("held-off").await;
    let mut st = Arc::into_inner(st).unwrap();
    st.mailboxes = false;
    let st = Arc::new(st);
    let ids = j!({ "ids": [id] });
    let deliver = format!("{HELD}/deliver");
    let r = call(&st, "t1", "POST", &deliver, ids.clone()).await;
    assert_eq!(r.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(call(&st, "t1", "GET", HELD, j!({})).await.0, StatusCode::OK);
    let r = call(&st, "t1", "POST", &format!("{HELD}/delete"), ids).await;
    assert_eq!(r.1["done"], 1);
}
