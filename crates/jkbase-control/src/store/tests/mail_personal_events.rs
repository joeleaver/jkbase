//! The `personal` stream after the gate: one submission for everybody, and what bounces and
//! complaints do and don't do.

use super::mail_personal::{DAY, JO, X, Y, mail_id, ready, write};
use super::mail_send::{NOW, SUFFIX, authorize, code, event, ok, req};
use super::*;
use crate::mail::policy::GateCounts;
use jkbase_common::mail_edge::{
    AuthorizeResponse, CheckResponse, EventOutcome, ProviderEventKind, RefusalCode, Stream,
};

const Z: &str = "z@d.example";

pub(super) fn own(to: &[&str]) -> Vec<String> {
    to.iter().map(|r| r.to_string()).collect()
}

pub(super) fn bounce(to: &[&str]) -> ProviderEventKind {
    ProviderEventKind::Bounce {
        permanent: true,
        recipients: own(to),
    }
}

pub(super) fn complaint(to: &[&str]) -> ProviderEventKind {
    ProviderEventKind::Complaint {
        recipients: own(to),
    }
}

/// A letter from jo that the provider took under the id `pid`.
pub(super) fn sent(s: &Store, to: &[&str], pid: &str, now: u64) -> String {
    let id = ok(write(s, JO, to, now)).send_id;
    let r = s.submitted_personal_send(&id, to, pid, now).unwrap();
    assert_eq!(r, ReportOutcome::Applied);
    id
}

pub(super) fn apply(
    s: &Store,
    n: &str,
    pid: &str,
    kind: ProviderEventKind,
    now: u64,
) -> EventApplied {
    s.apply_mail_event(&event(n, pid, kind), now).unwrap()
}

fn counts(s: &Store, now: u64) -> GateCounts {
    let c = s.mail_window_counts(&mail_id(s), Stream::Personal, now);
    c.unwrap().0
}

fn n(sent: u64, hard_bounces: u64, complaints: u64) -> GateCounts {
    GateCounts {
        sent,
        hard_bounces,
        complaints,
    }
}

#[test]
fn one_submission_settles_every_recipient() {
    let (_d, s, key) = ready();
    let id = ok(write(&s, JO, &[X, Y], NOW)).send_id;
    let took = |to: &[&str], pid: &str| s.submitted_personal_send(&id, to, pid, NOW).unwrap();
    assert_eq!(took(&[], "p1"), ReportOutcome::Rejected);
    assert_eq!(took(&[X, Z], "p1"), ReportOutcome::Rejected, "all or none");
    assert_eq!(took(&[X, Y], ""), ReportOutcome::Rejected);
    // The one-copy report isn't for it.
    let one = s.submitted_mail_send(&id, X, "p1", NOW).unwrap();
    assert_eq!(one, ReportOutcome::Rejected);
    assert_eq!(counts(&s, NOW), n(0, 0, 0));
    assert_eq!(took(&[X, "Y@d.example"], "p1"), ReportOutcome::Applied);
    assert_eq!(took(&[X, Y], "p1"), ReportOutcome::AlreadyDone);
    assert_eq!(took(&[X, Y], "p2"), ReportOutcome::Rejected);
    let r = s.get_mail_send(&id).unwrap().unwrap();
    assert_eq!(r.state, SendState::Submitted { at: NOW });
    assert_eq!((&r.sent[X][..], &r.sent[Y][..]), ("p1", "p1"));
    assert_eq!(counts(&s, NOW), n(2, 0, 0));
    // Two recipients; the bytes once.
    let u = s.list_usage_for_project("a", 0, u64::MAX).unwrap();
    let u = (
        u.iter().map(|b| b.mail_sent).sum::<u64>(),
        u.iter().map(|b| b.mail_bytes).sum::<u64>(),
    );
    assert_eq!(u, (2, 1000));
    // Nor is this report for the app's sends, or an id twice.
    let app = ok(authorize(&s, &req(&key, "app@a.example", &[X]))).send_id;
    let r = s.submitted_personal_send(&app, &[X], "p3", NOW).unwrap();
    assert_eq!(r, ReportOutcome::Rejected);
    let r = s.submitted_mail_send(&app, X, "p1", NOW).unwrap();
    assert_eq!(r, ReportOutcome::Rejected);
}

#[test]
fn what_never_goes_is_given_back() {
    let (_d, s, _) = ready();
    let reserved = |now| {
        let c = s.mail_window_counts(&mail_id(&s), Stream::Personal, now);
        c.unwrap().1
    };
    let a = ok(write(&s, JO, &[X, Y], NOW)).send_id;
    let b = ok(write(&s, JO, &[X, Y, Z], NOW)).send_id;
    assert_eq!(reserved(NOW), 5);
    s.release_mail_send(&a, NOW).unwrap();
    assert_eq!(reserved(NOW), 3);
    // The next day: to the day it was taken from.
    ok(write(&s, JO, &[X], NOW + DAY));
    s.fail_mail_send(&b, None, "refused", NOW + DAY).unwrap();
    assert_eq!((reserved(NOW), reserved(NOW + DAY)), (0, 1));
}

#[test]
fn an_event_counts_only_for_recipients_of_its_own_message() {
    let (_d, s, _) = ready();
    let id = sent(&s, &[X, Y], "p1", NOW);
    sent(&s, &[Z], "p2", NOW);
    let r = apply(&s, "n1", "p1", bounce(&["X@d.example", Z]), NOW);
    assert_eq!(r.outcome, EventOutcome::Applied);
    assert_eq!(counts(&s, NOW), n(3, 1, 0));
    // The same again, replayed or told anew.
    let r = apply(&s, "n1", "p1", bounce(&[X]), NOW);
    assert_eq!(r.outcome, EventOutcome::Duplicate);
    apply(&s, "n2", "p1", bounce(&[X]), NOW);
    assert_eq!(counts(&s, NOW), n(3, 1, 0));
    apply(&s, "n3", "p1", bounce(&[X, Y]), NOW);
    assert_eq!(counts(&s, NOW), n(3, 2, 0));
    let r = apply(&s, "n4", "nobody", bounce(&[X]), NOW);
    assert_eq!(r.outcome, EventOutcome::Unknown);
    let soft = ProviderEventKind::Bounce {
        permanent: false,
        recipients: own(&[Y]),
    };
    apply(&s, "n5", "p1", soft, NOW);
    let delivered = ProviderEventKind::Delivery {
        recipients: own(&[Y, Z]),
    };
    apply(&s, "n6", "p1", delivered, NOW);
    assert_eq!(counts(&s, NOW), n(3, 2, 0));
    let r = s.get_mail_send(&id).unwrap().unwrap();
    let seen = provider_outcomes(r.outcomes);
    assert_eq!(
        seen,
        [
            "bounce:x@d.example",
            "bounce:y@d.example",
            "delivery:y@d.example"
        ]
    );
    // People's letters are nothing for the app.
    assert!(
        s.list_tenant_mail_events(&mail_id(&s), 0, 9)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_complaint_counts_once_a_message_and_blocks_nobody() {
    let (_d, s, key) = ready();
    sent(&s, &[X, Y, Z], "p1", NOW);
    apply(&s, "n1", "p1", complaint(&["stranger@d.example"]), NOW);
    assert_eq!(counts(&s, NOW), n(3, 0, 0));
    apply(&s, "n2", "p1", complaint(&[X, Y]), NOW);
    assert_eq!(counts(&s, NOW), n(3, 0, 1));
    apply(&s, "n3", "p1", complaint(&[Z]), NOW);
    assert_eq!(counts(&s, NOW), n(3, 0, 1));
    sent(&s, &[X, Y, Z], "p2", NOW);
    apply(&s, "n4", "p2", complaint(&[X]), NOW);
    assert_eq!(counts(&s, NOW), n(6, 0, 2));
    assert!(s.list_mail_suppressions("a").unwrap().is_empty());
    ok(write(&s, JO, &[X, Y, Z], NOW));
    ok(authorize(&s, &req(&key, "app@a.example", &[X])));
}

#[test]
fn another_streams_suppression_does_not_count_nor_the_other_way() {
    let (_d, s, key) = ready();
    let app = || authorize(&s, &req(&key, "app@a.example", &[X]));
    let id = ok(app()).send_id;
    s.submitted_mail_send(&id, X, "tx", NOW).unwrap();
    apply(&s, "n0", "tx", complaint(&[X]), NOW);
    assert_eq!(code(app()), RefusalCode::Suppressed);
    let id = ok(write(&s, JO, &[X], NOW)).send_id;
    let go = CheckResponse::Proceed {
        recipients: own(&[X]),
    };
    assert_eq!(s.check_mail_send(&id, SUFFIX, NOW).unwrap(), go);
    s.lift_mail_suppression("a", X, LiftBy::Admin).unwrap();
    for i in 0..3 {
        let pid = format!("p{i}");
        sent(&s, &[X], &pid, NOW);
        apply(&s, &pid, &pid, bounce(&[X]), NOW);
    }
    assert_eq!(code(write(&s, JO, &[X], NOW)), RefusalCode::Suppressed);
    ok(app());
}

#[test]
fn the_third_bounce_in_a_week_refuses_the_address_for_a_week() {
    let (_d, s, _) = ready();
    let refused = |to: &str, now| s.personal_refusal("a", to, now).unwrap();
    let mut i = 0;
    let mut bounces = |to: &str, now| {
        i += 1;
        let pid = format!("p{i}");
        sent(&s, &[to], &pid, now);
        apply(&s, &pid, &pid, bounce(&[to]), now);
    };
    // Late letters, sent before the refusal.
    for pid in ["late1", "late2", "late3"] {
        sent(&s, &[X], pid, NOW);
    }
    bounces(X, NOW);
    bounces(X, NOW + DAY);
    assert_eq!(refused(X, NOW + DAY), None, "people mistype");
    // A week after the first: that one no longer counts.
    bounces(X, NOW + 7 * DAY);
    assert_eq!(refused(X, NOW + 7 * DAY), None);
    let queued = ok(write(&s, JO, &[X, Y], NOW + 7 * DAY)).send_id;
    let third = NOW + 8 * DAY - 1;
    bounces(X, third);
    let until = third + 7 * DAY;
    assert_eq!(refused("X@D.example", third), Some(until));
    assert_eq!(refused(Y, third), None);
    assert_eq!(code(write(&s, JO, &[Y, X], third)), RefusalCode::Suppressed);
    // A letter that waits goes to the others, for good.
    let left = CheckResponse::Proceed {
        recipients: own(&[Y]),
    };
    assert_eq!(s.check_mail_send(&queued, SUFFIX, third).unwrap(), left);
    assert_eq!(s.check_mail_send(&queued, SUFFIX, until).unwrap(), left);
    let r = s.get_mail_send(&queued).unwrap().unwrap();
    assert_eq!(r.suppressed, [X]);
    // The late ones neither make it longer nor count after it.
    for pid in ["late1", "late2", "late3"] {
        apply(&s, pid, pid, bounce(&[X]), until - 1);
    }
    assert_eq!(refused(X, until - 1), Some(until));
    assert_eq!(refused(X, until), None);
    bounces(X, until);
    bounces(X, until);
    assert_eq!(refused(X, until), None, "a new count");
    bounces(X, until);
    assert_eq!(refused(X, until), Some(until + 7 * DAY));
    assert_eq!(s.personal_refusal("nope", X, until).unwrap(), None);
    assert_eq!(s.personal_refusal("a", "no address", until).unwrap(), None);
}

#[test]
fn a_letter_whose_every_recipient_is_refused_is_dropped() {
    let (_d, s, _) = ready();
    let queued = ok(write(&s, JO, &[X], NOW)).send_id;
    for pid in ["p1", "p2", "p3"] {
        sent(&s, &[X], pid, NOW);
    }
    for pid in ["p1", "p2", "p3"] {
        apply(&s, pid, pid, bounce(&[X]), NOW);
    }
    let c = s.check_mail_send(&queued, SUFFIX, NOW).unwrap();
    assert!(matches!(c, CheckResponse::Drop { .. }));
}

/// 100 letters; then `bounced` of them bounce. Returns what the last one did.
fn gate_after(s: &Store, bounced: usize) -> EventApplied {
    let to: Vec<String> = (0..50).map(|i| format!("u{i}@d.example")).collect();
    let to: Vec<&str> = to.iter().map(String::as_str).collect();
    sent(s, &to, "g1", NOW);
    sent(s, &to, "g2", NOW);
    let mut last = None;
    for (i, r) in to[..bounced].iter().enumerate() {
        last = Some(apply(s, &format!("g{i}"), "g1", bounce(&[r]), NOW + 60));
    }
    last.unwrap()
}

#[test]
fn the_gate_waits_for_five_and_pauses_only_this_stream() {
    let (_d, s, key) = ready();
    assert_eq!(gate_after(&s, 4).paused, None, "4 of 100 would stop an app");
    let r = apply(&s, "g5", "g1", bounce(&["u4@d.example"]), NOW + 60);
    assert_eq!(r.paused, Some(("a".into(), Stream::Personal)));
    assert_eq!(code(write(&s, JO, &[X], NOW)), RefusalCode::Paused);
    ok(authorize(&s, &req(&key, "app@a.example", &[X])));
    let o = s.get_mail_outbound("a").unwrap().unwrap();
    assert_eq!(o.stream_paused.len(), 1);
    assert_eq!(o.warmup_start, NOW, "the app's warm-up goes on");
    assert_eq!(o.personal_warmup_start, Some(NOW + 60));
    let note = &o.stream_paused[&Stream::Personal].note;
    assert_eq!(note, "7-day: 100 sent, 5 hard bounces, 0 complaints");
    // Lifting everything restarts the stream it was about, and no other.
    s.unpause_mail_outbound("a", None, NOW + DAY).unwrap();
    let o = s.get_mail_outbound("a").unwrap().unwrap();
    assert!(o.stream_paused.is_empty());
    assert_eq!(o.warmup_start, NOW);
    assert_eq!(o.personal_warmup_start, Some(NOW + DAY));
}

/// And the other way: the app's gate leaves people's mail and its warm-up alone.
#[test]
fn the_apps_gate_leaves_this_stream_alone() {
    let (_d, s, key) = ready();
    ok(write(&s, JO, &[X], NOW));
    for i in 0..100 {
        let to = format!("u{i}@d.example");
        let id = ok(authorize(&s, &req(&key, "app@a.example", &[&to]))).send_id;
        s.submitted_mail_send(&id, &to, &to, NOW).unwrap();
    }
    let mut paused = None;
    for i in 0..4 {
        let to = format!("u{i}@d.example");
        paused = apply(&s, &to, &to, bounce(&[&to]), NOW + 60).paused;
    }
    assert_eq!(paused, Some(("a".into(), Stream::Transactional)));
    let AuthorizeResponse::Authorized(_) = write(&s, JO, &[X], NOW) else {
        panic!("refused");
    };
    s.unpause_mail_outbound("a", None, NOW + DAY).unwrap();
    let o = s.get_mail_outbound("a").unwrap().unwrap();
    assert_eq!(o.warmup_start, NOW + DAY);
    assert_eq!(o.personal_warmup_start, Some(NOW));
}

#[test]
fn bounces_go_when_they_count_for_nothing_and_with_the_project() {
    let (_d, s, _) = ready();
    let rows = || {
        let txn = s.db.begin_read().unwrap();
        let t = txn.open_table(MAIL_PERSONAL_BOUNCES).unwrap();
        t.iter().unwrap().count()
    };
    sent(&s, &[X, Y], "p1", NOW);
    apply(&s, "n1", "p1", bounce(&[X, Y]), NOW);
    for pid in ["p2", "p3"] {
        sent(&s, &[Y], pid, NOW + DAY);
        apply(&s, pid, pid, bounce(&[Y]), NOW + DAY);
    }
    s.gc_mail_ledger(NOW + 7 * DAY - 1).unwrap();
    assert_eq!(rows(), 2);
    s.gc_mail_ledger(NOW + 7 * DAY).unwrap();
    assert_eq!(rows(), 1, "Y is still refused");
    s.gc_mail_ledger(NOW + 8 * DAY).unwrap();
    assert_eq!(rows(), 0);
    sent(&s, &[X], "p9", NOW + 9 * DAY);
    apply(&s, "n9", "p9", bounce(&[X]), NOW + 9 * DAY);
    assert_eq!(rows(), 1);
    s.delete_mail_outbound("a").unwrap();
    assert_eq!(rows(), 0);
}
