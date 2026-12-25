//! The record of a mailbox's copy: it can't go before the copy may, whatever happens in between.

use super::mail_inbound::{all, receiver, report};
use super::mailboxes::{FREE, NOW, ROOM, mbx, spoil, two};
use super::*;
use crate::mail::policy::day_of;
use crate::store::test_support::by;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, AcceptedReport, DeliverResponse, InboundReserveResponse, MailboxTarget,
    RcptDefer,
};

const DAY: u64 = 86_400;
const JO: &str = "jo@a.example";

/// Project `a` with the mailbox `jo@a.example`, `postmaster@` and `abuse@` its aliases, which the VM
/// has confirmed; and `b`, another customer's.
pub(super) fn one() -> (tempfile::TempDir, Store, Mailbox) {
    let (d, s) = two();
    let jo = add(&s, JO);
    (d, s, jo)
}

fn add(s: &Store, address: &str) -> Mailbox {
    let m = s.add_mailbox("a", by("t1"), address, None, FREE, NOW);
    let m = m.unwrap().unwrap();
    assert!(
        s.mailbox_applied(&mbx(s, "a"), &m.id, m.revision, "7")
            .unwrap()
    );
    m
}

pub(super) fn target(s: &Store, m: &Mailbox) -> MailboxTarget {
    MailboxTarget {
        mbx_id: mbx(s, "a"),
        mailbox_id: m.id.clone(),
    }
}

pub(super) fn to(s: &Store, m: &Mailbox, addresses: &[&str]) -> Vec<AcceptedRecipient> {
    let one = |a: &&str| AcceptedRecipient {
        project_id: "a".into(),
        recipient: a.to_string(),
        mailbox: Some(target(s, m)),
    };
    addresses.iter().map(one).collect()
}

pub(super) fn reported(in_id: &str, to: &[AcceptedRecipient]) -> AcceptedReport {
    AcceptedReport {
        recipients: to.to_vec(),
        ..report(in_id, "a", &[])
    }
}

fn reserve(s: &Store, in_id: &str, to: &[AcceptedRecipient]) -> InboundReserveResponse {
    let r = s.reserve_mailbox_inbound(in_id, to, Some(1000), NOW);
    r.unwrap().unwrap()
}

/// Reserved, spooled and reported.
fn accept(s: &Store, in_id: &str, to: &[AcceptedRecipient]) {
    assert_eq!(reserve(s, in_id, to), InboundReserveResponse::Reserved);
    assert!(
        s.record_mailbox_inbound_accepted(&reported(in_id, to), NOW)
            .unwrap()
    );
}

fn answer(s: &Store, t: &MailboxTarget, in_id: &str) -> DeliverResponse {
    match s.mailbox_delivery(t, in_id).unwrap() {
        MailboxDelivery::Answer(a) => a,
        MailboxDelivery::Ready(r) => panic!("{r:?}"),
    }
}

fn ready(s: &Store, t: &MailboxTarget, in_id: &str) -> ReadyCopy {
    match s.mailbox_delivery(t, in_id).unwrap() {
        MailboxDelivery::Ready(r) => *r,
        MailboxDelivery::Answer(a) => panic!("{a:?}"),
    }
}

fn state(s: &Store, t: &MailboxTarget, in_id: &str) -> MailboxCopyState {
    s.mailbox_copy(t, in_id).unwrap().unwrap().state
}

fn undelivered(s: &Store, t: &MailboxTarget) -> u64 {
    Store::undelivered_in(&s.db.begin_read().unwrap(), t).unwrap()
}

fn received(s: &Store, t: &MailboxTarget, now: u64) -> u64 {
    let key = format!("{}|{}", t.mbx_id, t.mailbox_id);
    s.mail_received_today(&key, now).unwrap()
}

/// What the project was metered for: messages, bytes.
fn metered(s: &Store, project: &str) -> (u64, u64) {
    let u = s.sum_month_to_date(project, 0).unwrap();
    (u.mail_received, u.mail_received_bytes)
}

/// Every row of the inbound tables.
fn rows(s: &Store) -> Vec<(String, String)> {
    let txn = s.db.begin_read().unwrap();
    let mut out = Vec::new();
    for t in [
        MAIL_INBOUND,
        MAIL_INBOUND_BY_PROJECT,
        MAIL_INBOUND_DAILY,
        MAIL_INBOUND_RESERVED,
    ] {
        for e in txn.open_table(t).unwrap().iter().unwrap() {
            let (k, v) = e.unwrap();
            let v = String::from_utf8_lossy(v.value()).into_owned();
            out.push((k.value().to_string(), v));
        }
    }
    out
}

/// The row as the design's day 43 needs it: exempt from the cleanup while it waits, and then kept 30
/// days from being settled.
#[test]
fn a_lost_answer_on_day_43_still_hears_delivered() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let day = |n: u64| NOW + n * DAY;
    s.hold_mailbox_copy(&t, "in_01", HeldWhy::Refused, day(1))
        .unwrap();
    s.set_mailbox_copy_aside(&t, "in_01", day(14)).unwrap();
    s.gc_mail_inbound(day(42)).unwrap();
    assert_eq!(answer(&s, &t, "in_01"), DeliverResponse::SetAside);
    assert!(s.retry_mailbox_copy(&t, "in_01").unwrap());
    ready(&s, &t, "in_01");
    let end = || MailboxCopyEnd::Delivered;
    let settle = |now| s.settle_mailbox_copy(&t, "in_01", end(), now).unwrap();
    assert_eq!(settle(day(43)), InboundSettle::Applied);
    for d in [43, 44, 72, 73] {
        s.gc_mail_inbound(day(d)).unwrap();
        assert_eq!(answer(&s, &t, "in_01"), DeliverResponse::Delivered, "{d}");
        assert_eq!(settle(day(d)), InboundSettle::AlreadyDone);
    }
    s.gc_mail_inbound(day(73) + 1).unwrap();
    assert_eq!(s.mailbox_copy(&t, "in_01").unwrap(), None);
    // Gone, and nothing says the edge may drop one.
    assert!(matches!(
        answer(&s, &t, "in_01"),
        DeliverResponse::Hold { .. }
    ));
    assert_eq!(settle(day(74)), InboundSettle::Unknown);
}

#[test]
fn holding_a_copy() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    let hold = |why, now| s.hold_mailbox_copy(&t, "in_01", why, now).unwrap();
    let held = |why, since| Some(Held { why, since });
    assert!(!hold(HeldWhy::Failed, NOW), "no such copy");
    let all_to = to(&s, &jo, &[JO]);
    reserve(&s, "in_01", &all_to);
    assert!(!hold(HeldWhy::Failed, NOW), "not accepted");
    assert!(matches!(
        answer(&s, &t, "in_01"),
        DeliverResponse::Retry { .. }
    ));
    assert!(s.undelivered_copies(&t.mbx_id).unwrap().is_empty());
    s.record_mailbox_inbound_accepted(&reported("in_01", &all_to), NOW)
        .unwrap();
    let waits = |held| MailboxCopyState::Waiting { held };
    assert_eq!(state(&s, &t, "in_01"), waits(None));
    assert!(hold(HeldWhy::Failed, NOW + 50));
    assert!(hold(HeldWhy::NoRoom, NOW + 90));
    // The first failure's time, unless the clock was ahead then.
    assert_eq!(
        state(&s, &t, "in_01"),
        waits(held(HeldWhy::NoRoom, NOW + 50))
    );
    assert!(hold(HeldWhy::NoRoom, NOW + 20));
    let since_20 = held(HeldWhy::NoRoom, NOW + 20);
    assert_eq!(state(&s, &t, "in_01"), waits(since_20.clone()));
    // A try that was under way doesn't bring it back.
    assert!(s.set_mailbox_copy_aside(&t, "in_01", NOW + DAY).unwrap());
    assert!(hold(HeldWhy::Failed, NOW + DAY + 1));
    assert!(
        s.set_mailbox_copy_aside(&t, "in_01", NOW + 2 * DAY)
            .unwrap()
    );
    let aside = MailboxCopyState::SetAside {
        since: NOW + DAY,
        held: since_20,
    };
    assert_eq!(state(&s, &t, "in_01"), aside);
    assert_eq!(undelivered(&s, &t), 1000, "it takes up room even so");
    assert_eq!(s.undelivered_copies(&t.mbx_id).unwrap().len(), 1);
    assert!(s.undelivered_copies(&mbx(&s, "b")).unwrap().is_empty());
    assert!(s.retry_mailbox_copy(&t, "in_01").unwrap());
    assert_eq!(state(&s, &t, "in_01"), waits(None));

    let who = || MailboxCopyEnd::Deleted { who: "t1".into() };
    let end = s.settle_mailbox_copy(&t, "in_01", who(), NOW).unwrap();
    assert_eq!(end, InboundSettle::Applied);
    assert_eq!(answer(&s, &t, "in_01"), DeliverResponse::Deleted);
    // A delivery that was under way changes nothing any more.
    let end = s.settle_mailbox_copy(&t, "in_01", MailboxCopyEnd::Delivered, NOW);
    assert_eq!(end.unwrap(), InboundSettle::AlreadyDone);
    assert!(!hold(HeldWhy::Failed, NOW));
    assert!(!s.retry_mailbox_copy(&t, "in_01").unwrap());
    assert!(!s.set_mailbox_copy_aside(&t, "in_01", NOW).unwrap());
    assert_eq!(answer(&s, &t, "in_01"), DeliverResponse::Deleted);
    assert_eq!(undelivered(&s, &t), 0);
    assert!(s.undelivered_copies(&t.mbx_id).unwrap().is_empty());
}

/// Two addresses of one mailbox are one copy; every repeat of a call counts nothing twice, and a
/// release after the `250` takes nothing away.
#[test]
fn one_copy_a_mailbox_counted_once() {
    let (_d, s, jo) = one();
    let al = add(&s, "al@a.example");
    let (t, u) = (target(&s, &jo), target(&s, &al));
    let mut both = to(&s, &jo, &["Jo+x@A.example", "postmaster@a.example"]);
    both.extend(to(&s, &al, &["al@a.example"]));
    for _ in 0..2 {
        assert_eq!(
            reserve(&s, "in_01", &both),
            InboundReserveResponse::Reserved
        );
        assert_eq!((undelivered(&s, &t), received(&s, &t, NOW)), (1000, 1));
        assert_eq!(metered(&s, "a"), (0, 0));
    }
    let release = |from: &[MailboxTarget]| s.release_mailbox_inbound("in_01", from).unwrap();
    assert_eq!(release(std::slice::from_ref(&u)), 1);
    assert_eq!((undelivered(&s, &u), received(&s, &u, NOW)), (0, 0));
    assert_eq!((undelivered(&s, &t), received(&s, &t, NOW)), (1000, 1));
    assert_eq!(release(std::slice::from_ref(&u)), 0);
    assert_eq!(received(&s, &u, NOW), 0);
    assert_eq!(
        reserve(&s, "in_01", &both),
        InboundReserveResponse::Reserved
    );

    for _ in 0..2 {
        assert!(
            s.record_mailbox_inbound_accepted(&reported("in_01", &both), NOW)
                .unwrap()
        );
        assert_eq!((undelivered(&s, &t), received(&s, &t, NOW)), (1000, 1));
        assert_eq!((undelivered(&s, &u), received(&s, &u, NOW)), (1000, 1));
        assert_eq!(metered(&s, "a"), (2, 2000));
    }
    assert_eq!(release(&[t.clone(), u.clone()]), 0, "accepted");
    assert_eq!(
        reserve(&s, "in_01", &both),
        InboundReserveResponse::Reserved
    );
    let r = ready(&s, &t, "in_01");
    assert_eq!(
        r.copy.recipients,
        ["Jo+x@A.example", "postmaster@a.example"]
    );
    assert_eq!(
        (r.mailbox.address.as_str(), r.plane.project_id.as_str()),
        (JO, "a")
    );
    assert_eq!(r.copy.envelope_from, "a@sender.test");
    assert_eq!(r.room, jo.quota_bytes, "its own size isn't against it");
    // A late report after it was delivered.
    let end = || MailboxCopyEnd::Delivered;
    s.settle_mailbox_copy(&t, "in_01", end(), NOW).unwrap();
    s.record_mailbox_inbound_accepted(&reported("in_01", &both), NOW)
        .unwrap();
    assert_eq!(answer(&s, &t, "in_01"), DeliverResponse::Delivered);
    assert_eq!((undelivered(&s, &t), received(&s, &t, NOW)), (0, 1));
    assert_eq!(metered(&s, "a"), (2, 2000));
    ready(&s, &u, "in_01");
}

/// After the `250` nothing that happens to the address, the domain or the approval moves the copy.
#[test]
fn it_stays_the_mailboxs_it_was_accepted_for() {
    let (_d, s, jo) = one();
    let al = add(&s, "al@a.example");
    let (t, u) = (target(&s, &jo), target(&s, &al));
    let post = to(&s, &jo, &["postmaster@a.example"]);
    accept(&s, "in_01", &post);
    // Reserved, answered with `250`, not yet reported.
    reserve(&s, "in_02", &post);
    reserve(&s, "in_03", &post);
    let alias = MailboxChange {
        add_aliases: vec!["postmaster@a.example".into()],
        ..Default::default()
    };
    let moved = s.change_mailbox("a", by("t1"), "al@a.example", &alias, FREE, NOW);
    moved.unwrap().unwrap();
    // One that has no `250` yet is decided anew.
    let later = InboundReserveResponse::Defer {
        reason: RcptDefer::MailboxUnavailable,
    };
    assert_eq!(reserve(&s, "in_04", &post), later);
    let report = |id| {
        s.record_mailbox_inbound_accepted(&reported(id, &post), NOW)
            .unwrap()
    };
    assert!(report("in_02"));
    s.remove_domain("a.example").unwrap();
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    assert!(report("in_03"));
    for id in ["in_01", "in_02", "in_03"] {
        assert_eq!(ready(&s, &t, id).mailbox.id, jo.id, "{id}");
        assert!(s.mailbox_copy(&u, id).unwrap().is_none());
    }
    s.revoke_mail("a", "", NOW).unwrap();
    assert!(matches!(
        answer(&s, &t, "in_01"),
        DeliverResponse::Retry { .. }
    ));
    s.approve_mail("a", "", NOW).unwrap();
    ready(&s, &t, "in_01");

    // The purge takes it along and says so.
    let due = NOW + Store::MAILBOX_KEPT_SECS;
    assert_eq!(
        s.purge_mailbox(&t.mbx_id, &jo.id, due).unwrap(),
        MailboxPurge::Done
    );
    for id in ["in_01", "in_02", "in_03", "in_09"] {
        assert_eq!(answer(&s, &t, id), DeliverResponse::Purged, "{id}");
    }
    assert!(report("in_01"), "a late report brings nothing back");
    assert!(!rows(&s).iter().any(|(k, _)| k.contains(&jo.id)));
}

/// The project deleted, and its name another's: the old mail is purged and never the new one's.
#[test]
fn the_names_next_owner_gets_nothing() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    let old = to(&s, &jo, &[JO]);
    accept(&s, "in_01", &old);
    reserve(&s, "in_02", &old);
    let usage = metered(&s, "a");
    let p = s.get_project("a").unwrap().unwrap();
    s.remove_domain("a.example").unwrap();
    s.delete_mail_inbound("a").unwrap();
    s.delete_project("a").unwrap();
    // Before the teardown got to the mailboxes: kept.
    assert!(matches!(
        answer(&s, &t, "in_01"),
        DeliverResponse::Retry { .. }
    ));
    // It missed them altogether, and the name was taken.
    let next = Project {
        generation: None,
        tenant_id: Some("t9".into()),
        ..p
    };
    s.create_project(&next).unwrap();
    assert!(matches!(
        answer(&s, &t, "in_01"),
        DeliverResponse::Retry { .. }
    ));
    s.record_mailbox_inbound_accepted(&reported("in_02", &old), NOW)
        .unwrap();
    assert_eq!(metered(&s, "a"), usage, "not on the next owner's bill");
    s.approve_mail("a", "", NOW).unwrap();
    s.enable_mailboxes("a", "t9", ROOM, NOW).unwrap();
    for id in ["in_01", "in_02"] {
        assert_eq!(answer(&s, &t, id), DeliverResponse::Purged);
    }
    let new = mbx(&s, "a");
    assert!(s.undelivered_copies(&new).unwrap().is_empty());
    assert!(!rows(&s).iter().any(|(k, _)| k.starts_with("mbx-")));
    // Asked for by the new ids, the old mail isn't there.
    let mixed = MailboxTarget {
        mbx_id: new,
        ..t.clone()
    };
    assert!(matches!(
        answer(&s, &mixed, "in_01"),
        DeliverResponse::Hold { .. }
    ));
}

/// Messages that arrive together, each of which would fit alone.
#[test]
fn together_they_cannot_overfill_it() {
    let (_d, s, jo) = one();
    let mut small = jo.clone();
    (small.quota_bytes, small.vm_account_id) = (3500, Some("7".into()));
    spoil(&s, JO, &serde_json::to_vec(&small).unwrap());
    let to = to(&s, &jo, &[JO]);
    let got: Vec<_> = std::thread::scope(|scope| {
        let hs: Vec<_> = (0..8)
            .map(|i| {
                let (s, to) = (&s, &to);
                scope.spawn(move || reserve(s, &format!("in_{i:02x}"), to))
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let full = InboundReserveResponse::Defer {
        reason: RcptDefer::MailboxFull,
    };
    let taken = got
        .iter()
        .filter(|r| **r == InboundReserveResponse::Reserved);
    assert_eq!(taken.count(), 3, "{got:?}");
    assert_eq!(got.iter().filter(|r| **r == full).count(), 5, "{got:?}");
    let t = target(&s, &jo);
    assert_eq!((undelivered(&s, &t), received(&s, &t, NOW)), (3000, 3));
}

/// A message is taken for all its mailboxes or for none.
#[test]
fn all_or_none_and_the_daily_cap() {
    let (_d, s, jo) = one();
    let al = add(&s, "al@a.example");
    let (t, u) = (target(&s, &jo), target(&s, &al));
    let count = |t: &MailboxTarget, day, n: u64| {
        let key = format!("{}|{}:{day:010}", t.mbx_id, t.mailbox_id);
        let txn = s.db.begin_write().unwrap();
        txn.open_table(MAIL_INBOUND_DAILY)
            .unwrap()
            .insert(key.as_str(), n.to_string().as_bytes())
            .unwrap();
        txn.commit().unwrap();
    };
    let mut both = to(&s, &jo, &[JO]);
    both.extend(to(&s, &al, &["al@a.example"]));
    let capped = InboundReserveResponse::Defer {
        reason: RcptDefer::DailyCap,
    };
    for full in [&t, &u] {
        count(full, day_of(NOW), MAILBOX_RECEIVED_PER_DAY);
        assert_eq!(reserve(&s, "in_01", &both), capped);
        assert_eq!((undelivered(&s, &t), undelivered(&s, &u)), (0, 0));
        count(full, day_of(NOW), 0);
    }
    count(&t, day_of(NOW), MAILBOX_RECEIVED_PER_DAY - 1);
    assert_eq!(
        reserve(&s, "in_01", &both),
        InboundReserveResponse::Reserved
    );
    assert_eq!(reserve(&s, "in_02", &both), capped);
    // Not the app's cap, nor on it.
    assert_eq!(s.mail_received_today("a", NOW).unwrap(), 0);
    // Yesterday's place goes back to yesterday.
    count(&t, day_of(NOW + DAY), 5);
    assert_eq!(
        s.release_mailbox_inbound("in_01", &[t.clone(), u]).unwrap(),
        2
    );
    assert_eq!(received(&s, &t, NOW), MAILBOX_RECEIVED_PER_DAY - 1);
    assert_eq!(received(&s, &t, NOW + DAY), 5);
}

/// The clock leaps, forward or back, or the reservation ran out while the server was away: a copy
/// with a `250` is recorded and waits, and what nobody uses doesn't take up room for good.
#[test]
fn leaps_of_the_clock() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    let to = to(&s, &jo, &[JO]);
    const YEAR: u64 = 365 * DAY;
    accept(&s, "in_01", &to);
    s.hold_mailbox_copy(&t, "in_01", HeldWhy::Failed, NOW + YEAR)
        .unwrap();
    reserve(&s, "in_02", &to);
    assert_eq!(s.gc_mail_inbound(NOW + 3 * DAY).unwrap(), 0);
    s.gc_mail_inbound(NOW + YEAR).unwrap();
    assert!(s.mailbox_copy(&t, "in_02").unwrap().is_none());
    ready(&s, &t, "in_01");
    let report = reported("in_02", &to);
    for _ in 0..2 {
        assert!(s.record_mailbox_inbound_accepted(&report, NOW).unwrap());
    }
    ready(&s, &t, "in_02");
    assert_eq!(undelivered(&s, &t), 2000);
    assert_eq!(metered(&s, "a"), (2, 2000));

    // Made while the clock was a year ahead.
    let ahead = s.reserve_mailbox_inbound("in_03", &to, Some(1000), NOW + YEAR);
    assert_eq!(ahead.unwrap(), Some(InboundReserveResponse::Reserved));
    let end = || MailboxCopyEnd::Delivered;
    s.settle_mailbox_copy(&t, "in_01", end(), NOW + YEAR)
        .unwrap();
    s.gc_mail_inbound(NOW).unwrap();
    assert!(s.mailbox_copy(&t, "in_03").unwrap().is_none());
    assert_eq!(undelivered(&s, &t), 1000);
    // Kept 30 days, not a year and 30 days.
    assert_eq!(
        state(&s, &t, "in_01"),
        MailboxCopyState::Delivered { at: NOW }
    );
    s.gc_mail_inbound(NOW + 30 * DAY).unwrap();
    assert_eq!(answer(&s, &t, "in_01"), DeliverResponse::Delivered);
    s.gc_mail_inbound(NOW + 30 * DAY + 1).unwrap();
    assert!(s.mailbox_copy(&t, "in_01").unwrap().is_none());
}

/// No record is a reason to keep a copy, and so is one that can't be read or is a newer build's.
#[test]
fn what_is_not_known_is_kept() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    let held = |t: &MailboxTarget, id: &str| {
        let a = answer(&s, t, id);
        assert!(matches!(a, DeliverResponse::Hold { .. }), "{a:?}");
    };
    held(&t, "in_01");
    held(&t, "nonsense|");
    let bad = |mbx_id: &str, mailbox_id: &str| MailboxTarget {
        mbx_id: mbx_id.into(),
        mailbox_id: mailbox_id.into(),
    };
    held(&bad("a", "x|y"), "in_01");
    // Accepted for a mailbox there is no trace of: no record, and the others of the message get theirs.
    let mut both = to(&s, &jo, &[JO]);
    let mut lost = both[0].clone();
    let ghost = bad(&t.mbx_id, &auth::generate_mailbox_id("mb"));
    lost.mailbox = Some(ghost.clone());
    both.insert(0, lost);
    assert!(
        s.record_mailbox_inbound_accepted(&reported("in_01", &both), NOW)
            .unwrap()
    );
    held(&ghost, "in_01");
    ready(&s, &t, "in_01");

    let put = |v: &[u8]| {
        let key = format!("{}|{}|w|in_01", t.mbx_id, t.mailbox_id);
        let txn = s.db.begin_write().unwrap();
        let mut rows = txn.open_table(MAIL_INBOUND).unwrap();
        rows.insert(key.as_str(), v).unwrap();
        drop(rows);
        txn.commit().unwrap();
    };
    let mut newer = serde_json::to_value(s.mailbox_copy(&t, "in_01").unwrap()).unwrap();
    newer["state"] = "melting".into();
    put(newer.to_string().as_bytes());
    let before = rows(&s);
    assert!(matches!(
        answer(&s, &t, "in_01"),
        DeliverResponse::Retry { .. }
    ));
    let end = || MailboxCopyEnd::Delivered;
    assert!(
        s.hold_mailbox_copy(&t, "in_01", HeldWhy::Failed, NOW)
            .is_err()
    );
    assert!(s.retry_mailbox_copy(&t, "in_01").is_err());
    assert!(s.settle_mailbox_copy(&t, "in_01", end(), NOW).is_err());
    s.gc_mail_inbound(NOW + 5 * DAY).unwrap();
    assert_eq!(rows(&s), before);
    assert_eq!(undelivered(&s, &t), 1000, "its size counts");

    put(b"{");
    s.gc_mail_inbound(NOW + 5 * DAY).unwrap();
    assert!(
        s.mailbox_delivery(&t, "in_01").is_err(),
        "a 503: tried again"
    );
    assert_eq!(s.mailbox_rcpt(JO).unwrap(), MailboxRcpt::TryLater);
}

#[test]
fn malformed_requests_write_nothing() {
    let (_d, s, jo) = one();
    let good = to(&s, &jo, &[JO]);
    let app = AcceptedRecipient {
        mailbox: None,
        ..good[0].clone()
    };
    let mut strange = good[0].clone();
    strange.mailbox.as_mut().unwrap().mailbox_id = "mb-1|w".into();
    let before = rows(&s);
    let many = vec![good[0].clone(); MAX_INBOUND_RECIPIENTS + 1];
    let mixed = [good[0].clone(), app];
    for (id, to, size) in [
        ("in_01", &good[..], None),
        ("in_01", &good, Some(0)),
        (
            "in_01",
            &good,
            Some(jkbase_common::mail_inbound::MAX_INBOUND_MESSAGE_BYTES + 1),
        ),
        ("in_zz", &good, Some(1)),
        ("in_01", &[], Some(1)),
        ("in_01", &many, Some(1)),
        ("in_01", &mixed, Some(1)),
        ("in_01", std::slice::from_ref(&strange), Some(1)),
    ] {
        assert_eq!(s.reserve_mailbox_inbound(id, to, size, NOW).unwrap(), None);
        if size == Some(1) {
            assert!(
                !s.record_mailbox_inbound_accepted(&reported(id, to), NOW)
                    .unwrap()
            );
        }
    }
    // Nor does the app's side take a mailbox's.
    assert!(
        s.reserve_mail_inbound("in_01", &good, NOW, &all)
            .unwrap()
            .is_none()
    );
    assert!(
        !s.record_mail_inbound_accepted(&reported("in_01", &good), NOW, &all)
            .unwrap()
    );
    assert_eq!(rows(&s), before);
}

/// App mail's rows are what they were, byte for byte, and are cleaned up as before, with a mailbox's
/// beside them; which the app's log, cleanup and teardown don't touch.
#[test]
fn app_mail_is_as_it_was() {
    let (_d, s, jo) = one();
    receiver(&s, "p1", "t1", "acme.test");
    let to_app = report("in_0a", "p1", &["Info@acme.test"]);
    s.reserve_mail_inbound("in_0a", &to_app.recipients, NOW, &all)
        .unwrap()
        .unwrap();
    let is = |k: &str, v: &str| (k.to_string(), v.to_string());
    let day = day_of(NOW);
    assert_eq!(
        rows(&s),
        [
            is(&format!("p1:{day:010}"), "1"),
            is(
                "in_0a|p1|info@acme.test",
                r#"{"day":11,"created_unix":1000000}"#
            ),
        ]
    );
    s.record_mail_inbound_accepted(&to_app, NOW, &all).unwrap();
    let app = [
        is(
            "in_0a|p1|info@acme.test",
            r#"{"in_id":"in_0a","project_id":"p1","recipient":"Info@acme.test","envelope_from":"a@sender.test","remote_ip":"192.0.2.1","size":1000,"created_unix":1000000,"state":"queued"}"#,
        ),
        is(
            "p1:00000000000001000000:in_0a|p1|info@acme.test",
            "in_0a|p1|info@acme.test",
        ),
        is(&format!("p1:{day:010}"), "1"),
    ];
    assert_eq!(rows(&s), app);

    let t = target(&s, &jo);
    accept(&s, "in_0b", &to(&s, &jo, &[JO]));
    let apps = |s: &Store| {
        let mut r = rows(s);
        r.retain(|(k, _)| !k.starts_with("mbx-"));
        r
    };
    assert_eq!(apps(&s), app);
    assert_eq!(s.list_mail_inbound("p1", 9).unwrap().len(), 1);
    assert!(s.list_mail_inbound("a", 9).unwrap().is_empty());
    // Unsettled, and gone after 30 days all the same.
    assert_eq!(
        s.gc_mail_inbound(NOW + 30 * DAY).unwrap(),
        2,
        "the day counters"
    );
    assert_eq!(apps(&s), app[..2]);
    assert_eq!(s.gc_mail_inbound(NOW + 30 * DAY + 1).unwrap(), 1);
    assert_eq!(apps(&s), []);
    s.delete_mail_inbound("a").unwrap();
    ready(&s, &t, "in_0b");
    // The store can still be copied, by this build or one before it: no table is new.
    let dir = tempfile::tempdir().unwrap();
    s.snapshot_to(&dir.path().join("copy")).unwrap();
}
