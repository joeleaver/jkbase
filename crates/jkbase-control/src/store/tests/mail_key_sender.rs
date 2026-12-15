//! `mail_key_sender`: the edge's pre-body admission answers only for a key whose project can send
//! now, and names its tenant (what the edge charges a body to).

use super::mail_send::{NOW, sender};
use super::*;
use jkbase_common::mail_edge::Stream;

fn who(store: &Store, secret: &str) -> Option<(String, String)> {
    store
        .mail_key_sender(secret)
        .unwrap()
        .map(|k| (k.tenant_id, k.project_id))
}

#[test]
fn only_a_key_that_can_send_now_is_known() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let known = Some(("t1".to_string(), "a".to_string()));
    assert_eq!(who(&store, &a), known);
    assert_eq!(who(&store, "jkmk_wrong"), None);

    // A key on a project that was never approved: free to mint, so it must buy nothing.
    project(&store, "b", "t1");
    let MailKeyCreate::Created(_, b) = store.create_mail_key("b", "t1", "k").unwrap() else {
        panic!()
    };
    assert_eq!(who(&store, &b), None, "not approved");
    store.request_mail_outbound("b", "t1", "", NOW).unwrap();
    assert_eq!(who(&store, &b), None, "requested only");
    store.approve_mail_outbound("b", NOW).unwrap();
    assert_eq!(who(&store, &b), None, "approved, not provisioned yet");

    // Pauses: platform-wide, project, its only stream.
    store.set_global_mail_pause(true, "incident", NOW).unwrap();
    assert_eq!(who(&store, &a), None, "paused platform-wide");
    store.set_global_mail_pause(false, "", NOW).unwrap();
    store.pause_mail_outbound("a", None, "abuse", NOW).unwrap();
    assert_eq!(who(&store, &a), None, "project paused");
    store.unpause_mail_outbound("a", None, NOW).unwrap();
    store
        .pause_mail_outbound("a", Some(Stream::Transactional), "gate", NOW)
        .unwrap();
    assert_eq!(who(&store, &a), None, "its only stream paused");
    store.unpause_mail_outbound("a", None, NOW).unwrap();
    assert_eq!(who(&store, &a), known);

    // Over its bandwidth quota.
    let mut status = QuotaStatus {
        project_id: "a".into(),
        bandwidth_blocked: true,
        blocked_reason: Some("over".into()),
        blocked_at: NOW,
        blocked_month: 0,
    };
    store.save_quota_status(&status).unwrap();
    assert_eq!(who(&store, &a), None, "bandwidth-blocked");
    status.bandwidth_blocked = false;
    store.save_quota_status(&status).unwrap();
    assert_eq!(who(&store, &a), known);
    let _ = std::fs::remove_file(&path);
}
