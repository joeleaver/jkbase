//! Suppression of mail already in the spool: what the pre-submit check does to a send whose
//! recipients bounced or complained after the gate let it through.

use super::mail_marketing::{mk_req, mk_sender};
use super::mail_send::{NOW, SUFFIX, authorize, ok, req, sender};
use super::*;
use jkbase_common::mail_edge::{CheckResponse, ProviderEvent, ProviderEventKind, Stream};

/// A recipient suppressed while the send waits in the spool is taken off it for good; the rest
/// still go, and the cap, metering and events count only them.
#[test]
fn recipients_suppressed_while_queued_are_dropped() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let mail_id = store.get_mail_outbound("a").unwrap().unwrap().mail_id;
    let reserved = || {
        let w = store.mail_window_counts(&mail_id, Stream::Transactional, NOW);
        w.unwrap().1
    };
    let to = ["x@d.example", "y@d.example", "z@d.example"];
    let id = ok(authorize(&store, &req(&a, "hi@a.example.com", &to))).send_id;
    let proceed = |r: &[&str]| CheckResponse::Proceed {
        recipients: r.iter().map(|s| s.to_string()).collect(),
    };
    let check = |id: &str| store.check_mail_send(id, SUFFIX, NOW).unwrap();
    assert_eq!(check(&id), proceed(&to));
    assert_eq!(reserved(), 3);

    store.put_test_suppression("a", "x@d.example", SuppressionReason::HardBounce);
    store.put_test_suppression("a", "z@d.example", SuppressionReason::Complaint);
    // Asked twice (a retry, or an edge restart): the same answer, the reservation returned once.
    for _ in 0..2 {
        assert_eq!(check(&id), proceed(&["y@d.example"]));
        assert_eq!(reserved(), 1);
    }
    // Lifting it later doesn't put the recipient back on a send already cut down.
    let lifted = store.lift_mail_suppression("a", "x@d.example", LiftBy::Owner);
    assert!(matches!(lifted.unwrap(), SuppressionLift::Lifted(_)));
    assert_eq!(check(&id), proceed(&["y@d.example"]));

    store
        .submitted_mail_send(&id, "y@d.example", "p1", NOW)
        .unwrap();
    let mtd = store.sum_month_to_date("a", 0).unwrap();
    assert_eq!((mtd.mail_sent, mtd.mail_bytes), (1, 1000));
    let rec = store.get_mail_send(&id).unwrap().unwrap();
    assert_eq!(rec.recipients, ["y@d.example"]);
    assert_eq!(rec.suppressed, ["x@d.example", "z@d.example"]);
    // Nor can an event for this copy name somebody it didn't go to.
    let bounce = ProviderEvent {
        notification_id: "n1".into(),
        provider_message_id: "p1".into(),
        kind: ProviderEventKind::Bounce {
            permanent: true,
            recipients: vec!["x@d.example".into(), "y@d.example".into()],
        },
        timestamp: NOW,
        said: Default::default(),
    };
    store.apply_mail_event(&bounce, NOW).unwrap();
    let rec = store.get_mail_send(&id).unwrap().unwrap();
    assert_eq!(rec.outcomes.len(), 1, "{:?}", rec.outcomes);
    assert!(rec.outcomes.iter().all(|o| o.ends_with(":y@d.example")));

    // Nobody left: dropped, with the whole reservation returned exactly once.
    let id = ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["v@d.example", "w@d.example"]),
    ))
    .send_id;
    assert_eq!(reserved(), 3);
    store.put_test_suppression("a", "v@d.example", SuppressionReason::HardBounce);
    store.put_test_suppression("a", "w@d.example", SuppressionReason::HardBounce);
    for _ in 0..2 {
        assert!(matches!(check(&id), CheckResponse::Drop { .. }));
    }
    store.fail_mail_send(&id, None, "dropped", NOW).unwrap();
    assert_eq!(reserved(), 1);
    let _ = std::fs::remove_file(&path);
}

/// A paused send keeps its recipients: they are judged when it may actually go.
#[test]
fn a_held_send_is_not_cut_down() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let r = req(&a, "hi@a.example.com", &["x@d.example", "y@d.example"]);
    let id = ok(authorize(&store, &r)).send_id;
    store.put_test_suppression("a", "x@d.example", SuppressionReason::HardBounce);
    store.pause_mail_outbound("a", None, "abuse", NOW).unwrap();
    assert!(matches!(
        store.check_mail_send(&id, SUFFIX, NOW).unwrap(),
        CheckResponse::Hold { .. }
    ));
    let rec = store.get_mail_send(&id).unwrap().unwrap();
    assert_eq!((rec.recipients.len(), rec.suppressed.len()), (2, 0));
    let _ = std::fs::remove_file(&path);
}

/// How long a refusal is taken for a passing one: only soon after a change, counted from the first
/// one, and anew after another change.
#[test]
fn a_refusal_may_pass_only_for_minutes_after_a_change() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let send = || {
        let r = req(&a, "hi@sub.a.example.com", &["x@d.example"]);
        ok(authorize(&store, &r)).send_id
    };
    let id = send();
    let waits = |id: &str, t: u64| {
        let v = store.check_refused_mail_send(id, SUFFIX, t).unwrap();
        matches!(v, CheckResponse::Hold { .. })
    };
    let goes = |t: u64| {
        let v = store.check_mail_send(&id, SUFFIX, t).unwrap();
        matches!(v, CheckResponse::Proceed { .. })
    };
    let mail_id = store.get_mail_outbound("a").unwrap().unwrap().mail_id;
    let lifted = |t: u64| {
        let mut p = store.get_mail_provisioned(&mail_id).unwrap().unwrap();
        p.pause_confirmed(Stream::Transactional, false, t);
        store.put_mail_provisioned(&p).unwrap();
    };
    assert!(!waits(&id, NOW), "no change on record: final");
    lifted(NOW);
    let first = NOW + 1000;
    assert!(waits(&id, first) && goes(first + 60));
    assert!(waits(&id, first + 60) && waits(&id, first + REFUSED_RETRY_SECS - 101));
    assert!(!waits(&send(), NOW + SETTLING_SECS), "too long after it");
    let end = first + REFUSED_RETRY_SECS;
    assert!(!waits(&id, end) && !waits(&id, end + 1));
    // Paused and lifted again, and seen as held in between or not: a count of its own.
    lifted(end + 10);
    assert!(waits(&id, end + 20) && waits(&id, end + REFUSED_RETRY_SECS));
    assert!(!waits(&id, end + 20 + REFUSED_RETRY_SECS));
    // A pause wins, and the count starts again after it.
    store.pause_mail_outbound("a", None, "", NOW).unwrap();
    assert!(waits(&id, end + 20 + REFUSED_RETRY_SECS));
    let rec = store.get_mail_send(&id).unwrap().unwrap();
    assert!(!rec.waiting.unwrap().refused);
    let _ = std::fs::remove_file(&path);
}

/// A marketing send has one recipient: suppressed while queued, the whole send is dropped, and
/// stays dropped however often the edge asks.
#[test]
fn a_queued_marketing_send_to_a_suppressed_recipient_is_dropped() {
    let (store, path) = tmp_db();
    let a = mk_sender(&store, "a", "t1", "a.example.com");
    let mail_id = store.get_mail_outbound("a").unwrap().unwrap().mail_id;
    let reserved = || {
        let w = store.mail_window_counts(&mail_id, Stream::Marketing, NOW);
        w.unwrap().1
    };
    let id = ok(authorize(&store, &mk_req(&a, "u@d.example", "news"))).send_id;
    assert_eq!(reserved(), 1);
    store.put_test_suppression("a", "u@d.example", SuppressionReason::Complaint);
    for _ in 0..2 {
        assert!(matches!(
            store.check_mail_send(&id, SUFFIX, NOW).unwrap(),
            CheckResponse::Drop { .. }
        ));
        assert_eq!(reserved(), 0);
    }
    let _ = std::fs::remove_file(&path);
}
