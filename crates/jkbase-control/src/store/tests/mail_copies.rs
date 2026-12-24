//! One copy per recipient: each has its own provider id, outcome, meter and refund, and an event
//! touches only the recipient its id was recorded for.

use super::mail_send::*;
use super::*;
use crate::mail::policy::GateCounts;
use jkbase_common::mail_edge::{CheckResponse, EventOutcome, ProviderEventKind, Stream};

const X: &str = "x@d.example";
const Y: &str = "y@d.example";
const Z: &str = "z@d.example";

/// The provider accepts every copy still to go, under `{prefix}:{recipient}`.
pub(super) fn submit_each(store: &Store, send_id: &str, prefix: &str) {
    for to in store.get_mail_send(send_id).unwrap().unwrap().recipients {
        let o = store.submitted_mail_send(send_id, &to, &format!("{prefix}:{to}"), NOW);
        assert_eq!(o.unwrap(), ReportOutcome::Applied);
    }
}

fn setup() -> (Store, std::path::PathBuf, String, String) {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let id = ok(authorize(&store, &req(&a, "hi@a.example.com", &[X, Y, Z]))).send_id;
    (store, path, a, id)
}

fn counts(store: &Store) -> (GateCounts, u64) {
    let mail_id = store.get_mail_outbound("a").unwrap().unwrap().mail_id;
    store
        .mail_window_counts(&mail_id, Stream::Transactional, NOW)
        .unwrap()
}

/// SES names everyone the message went to at the complainer's domain. Only the one whose copy it
/// was is suppressed and counted, even while other copies are still to go.
#[test]
fn a_complaint_blames_only_the_recipient_of_that_copy() {
    let (store, path, a, id) = setup();
    store.submitted_mail_send(&id, X, "px", NOW).unwrap();
    store.submitted_mail_send(&id, Y, "py", NOW).unwrap();
    let complaint = |n: &str, pid: &str| {
        let recipients = [X, Y, Z].map(String::from).to_vec();
        let ev = event(n, pid, ProviderEventKind::Complaint { recipients });
        store.apply_mail_event(&ev, NOW).unwrap().outcome
    };
    let suppressed = || {
        let v = store.list_mail_suppressions("a").unwrap();
        v.into_iter().map(|s| s.address).collect::<Vec<_>>()
    };
    assert_eq!(complaint("n1", "px"), EventOutcome::Applied);
    assert_eq!(suppressed(), [X]);
    assert_eq!(counts(&store).0.complaints, 1);
    ok(authorize(&store, &req(&a, "hi@a.example.com", &[Y, Z])));
    // Z's own copy still goes; X's is already sent and stays on the record.
    let left = CheckResponse::Proceed {
        recipients: vec![Z.into()],
    };
    assert_eq!(store.check_mail_send(&id, SUFFIX, NOW).unwrap(), left);
    assert_eq!(complaint("n2", "py"), EventOutcome::Applied);
    assert_eq!(suppressed(), [X, Y]);
    assert_eq!(counts(&store).0.complaints, 2);
    let _ = std::fs::remove_file(&path);
}

/// Each copy is metered, counted and refunded by itself, every report is safe to repeat, and the
/// send finishes when nobody is left.
#[test]
fn copies_settle_one_by_one() {
    use ReportOutcome::{AlreadyDone, Applied, Rejected};
    let (store, path, a, id) = setup();
    let sent = |to: &str, pid: &str| store.submitted_mail_send(&id, to, pid, NOW).unwrap();
    let fail = |to: Option<&str>| store.fail_mail_send(&id, to, "refused", NOW).unwrap();
    let metered = || {
        let m = store.sum_month_to_date("a", 0).unwrap();
        (m.mail_sent, m.mail_bytes)
    };
    let rec = || store.get_mail_send(&id).unwrap().unwrap();

    assert_eq!(sent(X, "px"), Applied);
    assert_eq!((metered(), counts(&store).0.sent), ((1, 1000), 1));
    assert_eq!(sent("X@D.example", "px"), AlreadyDone);
    // Not a second copy to X, not an id that names X's copy, not a stranger.
    assert_eq!(sent(X, "px2"), Rejected);
    assert_eq!(sent(Y, "px"), Rejected);
    assert_eq!(sent("eve@d.example", "pe"), Rejected);
    assert_eq!(fail(Some(X)), Rejected);
    assert_eq!(fail(Some("eve@d.example")), Rejected);
    assert_eq!(store.release_mail_send(&id, NOW).unwrap(), Rejected);
    assert_eq!((metered(), counts(&store).1), ((1, 1000), 3));
    assert_eq!(rec().state, SendState::Authorized);

    assert_eq!(fail(Some(Y)), Applied);
    assert_eq!(fail(Some(Y)), AlreadyDone);
    assert_eq!(sent(Y, "py"), Rejected);
    assert_eq!(counts(&store).1, 2);
    assert_eq!(rec().state, SendState::Authorized);

    // The rest: only Z is left to fail, and X having gone makes the send a submitted one.
    assert_eq!(fail(None), Applied);
    assert_eq!(fail(None), Rejected);
    assert_eq!((metered(), counts(&store).1), ((1, 1000), 1));
    let r = rec();
    assert_eq!(r.state, SendState::Submitted { at: NOW });
    assert_eq!(r.sent.keys().collect::<Vec<_>>(), [X]);
    assert_eq!(r.unsent.keys().collect::<Vec<_>>(), [Y, Z]);
    let failed = store.list_mail_sends("a", 10, true).unwrap();
    assert_eq!(failed.len(), 1, "a partly failed send shows under --failed");

    // Another send can't claim an id already recorded (it would re-attribute events).
    let s2 = ok(authorize(&store, &req(&a, "hi@a.example.com", &[X]))).send_id;
    let o = store.submitted_mail_send(&s2, X, "px", NOW).unwrap();
    assert_eq!(o, Rejected);
    // Nothing sent at all is a failed send.
    assert_eq!(
        store.fail_mail_send(&s2, None, "expired", NOW).unwrap(),
        Applied
    );
    assert_eq!(
        store.fail_mail_send(&s2, None, "expired", NOW).unwrap(),
        AlreadyDone
    );
    let r = store.get_mail_send(&s2).unwrap().unwrap();
    assert!(matches!(r.state, SendState::Failed { .. }));
    let _ = std::fs::remove_file(&path);
}

/// The last ones waiting get suppressed after others were sent: the edge is told to drop the
/// rest, and the send ends as sent.
#[test]
fn a_half_sent_message_whose_rest_is_suppressed_ends_as_submitted() {
    let (store, path, _, id) = setup();
    store.submitted_mail_send(&id, X, "px", NOW).unwrap();
    // X too: their copy has gone, so it stays sent, not suppressed.
    for to in [X, Y, Z] {
        store.put_test_suppression("a", to, SuppressionReason::HardBounce);
    }
    let check = store.check_mail_send(&id, SUFFIX, NOW).unwrap();
    assert!(matches!(check, CheckResponse::Drop { .. }), "{check:?}");
    store.fail_mail_send(&id, None, "dropped", NOW).unwrap();
    let r = store.get_mail_send(&id).unwrap().unwrap();
    assert_eq!(r.state, SendState::Submitted { at: NOW });
    assert_eq!(
        (r.recipients, r.suppressed),
        (vec![X.into()], vec![Y.into(), Z.into()])
    );
    assert!(r.unsent.is_empty());
    assert_eq!(counts(&store).1, 1);
    let _ = std::fs::remove_file(&path);
}

/// Deleting a send frees every copy's provider id, finished or not.
#[test]
fn removing_a_send_forgets_all_its_provider_ids() {
    let (store, path, _, id) = setup();
    store.submitted_mail_send(&id, X, "px", NOW).unwrap();
    store.submitted_mail_send(&id, Y, "py", NOW).unwrap();
    let ids = || {
        let txn = store.db.begin_read().unwrap();
        let t = txn.open_table(MAIL_PROVIDER_IDS).unwrap();
        t.iter().unwrap().count()
    };
    assert_eq!(ids(), 2);
    store
        .gc_mail_ledger(NOW + crate::store::SEND_RETENTION_SECS + 1)
        .unwrap();
    assert!(store.get_mail_send(&id).unwrap().is_none());
    assert_eq!(ids(), 0);
    let _ = std::fs::remove_file(&path);
}
