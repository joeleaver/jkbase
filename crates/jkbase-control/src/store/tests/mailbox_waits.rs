//! Mail that waits: how long, what its owner is told of it, and that nothing goes untold.

use super::mailbox_held::{accept, one, target, to};
use super::mailboxes::{NOW, mbx};
use super::*;
use crate::mail::dkim::{Selector, generate_dkim_key};
use crate::mail::mailbox_notices::pass;
use crate::store::test_support::by;
use jkbase_common::mail_edge::{EventOutcome, ProviderEvent, ProviderEventKind};
use jkbase_common::mail_inbound::{DeliverResponse, MailboxTarget};
use jkbase_common::mail_notice::NoticeItem;

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;
const JO: &str = "jo@a.example";
const SUFFIX: &str = "m.test";

/// `secs` of the server's running time, in rounds of an hour, at the date `NOW`.
fn later(s: &Store, secs: u64) {
    for _ in 0..secs.div_ceil(HOUR) {
        pass(s, HOUR, NOW).unwrap();
    }
}

/// Notices can go: the provider has their tenant, and the owner an address.
fn ready(s: &Store) {
    let key = generate_dkim_key(Selector::Jk1, NOW).unwrap();
    s.put_platform_mail_identity_if_absent(PlatformMailIdentity {
        domain: platform_confirm_domain(SUFFIX),
        key,
        provider_ready: true,
        notices_ready: true,
    })
    .unwrap();
    let owner = Tenant {
        id: "t1".into(),
        email: "owner@example.net".into(),
        password_hash: None,
        created_at: 1,
    };
    s.create_tenant(&owner).unwrap();
}

fn lease(s: &Store) -> Vec<NoticeItem> {
    s.lease_mailbox_notices(20, SUFFIX, NOW).unwrap()
}

/// The one notice that is due, sent as `provider_id`.
fn send(s: &Store, provider_id: &str) -> NoticeItem {
    let mut l = lease(s);
    assert_eq!(l.len(), 1, "{l:?}");
    let id = &l[0].notice_id;
    let sent = s.mailbox_notice_sent(id, provider_id).unwrap();
    assert_eq!(sent, ReportOutcome::Applied);
    l.remove(0)
}

fn event(n: &str, provider_id: &str, kind: ProviderEventKind) -> ProviderEvent {
    ProviderEvent {
        notification_id: n.into(),
        provider_message_id: provider_id.into(),
        kind,
        timestamp: NOW,
        said: Default::default(),
    }
}

fn bounce(n: &str, provider_id: &str) -> ProviderEvent {
    let kind = ProviderEventKind::Bounce {
        permanent: true,
        recipients: vec!["owner@example.net".into()],
    };
    event(n, provider_id, kind)
}

fn answer(s: &Store, t: &MailboxTarget, in_id: &str) -> Option<DeliverResponse> {
    match s.mailbox_delivery(t, in_id).unwrap() {
        MailboxDelivery::Answer(a) => Some(a),
        MailboxDelivery::Ready(_) => None,
    }
}

fn waiting(ids: &[&str]) -> (tempfile::TempDir, Store, MailboxTarget) {
    let (d, s, jo) = one();
    ready(&s);
    for id in ids {
        accept(&s, id, &to(&s, &jo, &[JO]));
    }
    let t = target(&s, &jo);
    (d, s, t)
}

#[test]
fn a_letter_is_told_of_twice_before_it_goes() {
    let (_d, s, t) = waiting(&["in_01"]);
    later(&s, HOUR);
    assert!(lease(&s).is_empty(), "not an hour old yet");
    later(&s, HOUR);
    let first = send(&s, "p1");
    assert_eq!((first.news.held, first.news.set_aside), (1, 0));
    assert_eq!(first.to, "owner@example.net");
    assert_eq!(first.news.mailboxes[0].address, JO);
    later(&s, 13 * DAY);
    assert_eq!(answer(&s, &t, "in_01"), None, "tried for 14 days");
    assert!(lease(&s).is_empty(), "and told once");
    later(&s, DAY + HOUR);
    assert_eq!(answer(&s, &t, "in_01"), Some(DeliverResponse::SetAside));
    let second = send(&s, "p2");
    assert_eq!((second.news.held, second.news.set_aside), (0, 1));
    later(&s, 29 * DAY);
    assert_eq!(answer(&s, &t, "in_01"), Some(DeliverResponse::SetAside));
    later(&s, DAY);
    assert_eq!(answer(&s, &t, "in_01"), Some(DeliverResponse::Deleted));
    let log = s.mailbox_changes("a", 2).unwrap();
    let said: Vec<_> = log.iter().map(|e| (e.what.as_str(), e.count)).collect();
    assert_eq!(said, [("mail_deleted", 1), ("mail_set_aside", 1)]);
    assert!(log.iter().all(|e| e.address == JO && e.who == "system"));
}

#[test]
fn what_its_owner_wasnt_told_of_waits_for_ever() {
    let (_d, s, t) = waiting(&["in_01"]);
    // Leased time and again, and never sent.
    later(&s, 20 * DAY);
    assert_eq!(answer(&s, &t, "in_01"), None);
    let l = lease(&s);
    let id = &l[0].notice_id;
    s.mailbox_notice_failed(id, false).unwrap();
    pass(&s, 600, NOW).unwrap();
    assert!(lease(&s).is_empty(), "not at every round");
    later(&s, HOUR);
    // Sent at last. It is set aside, and the next can't be sent.
    let l = lease(&s);
    s.mailbox_notice_sent(&l[0].notice_id, "p1").unwrap();
    later(&s, 40 * DAY);
    assert_eq!(answer(&s, &t, "in_01"), Some(DeliverResponse::SetAside));
    // Refused for good: a day until the next try.
    s.mailbox_notice_failed(&lease(&s)[0].notice_id, true)
        .unwrap();
    later(&s, 2 * HOUR);
    assert!(lease(&s).is_empty());
    later(&s, DAY);
    send(&s, "p2");
    later(&s, 29 * DAY);
    assert_eq!(answer(&s, &t, "in_01"), Some(DeliverResponse::SetAside));
    later(&s, DAY);
    assert_eq!(answer(&s, &t, "in_01"), Some(DeliverResponse::Deleted));
}

#[test]
fn no_date_ages_a_letter() {
    let (_d, s, t) = waiting(&["in_01"]);
    later(&s, 2 * HOUR);
    send(&s, "p1");
    // Years ahead, back again, and rounds in which no time passed.
    for now in [NOW + 9000 * DAY, 5, NOW, NOW + 9000 * DAY] {
        for _ in 0..3 {
            pass(&s, 0, now).unwrap();
        }
    }
    assert_eq!(answer(&s, &t, "in_01"), None);
    // A call can't add more than an hour.
    pass(&s, 90 * DAY, NOW).unwrap();
    pass(&s, 0, NOW).unwrap();
    assert_eq!(answer(&s, &t, "in_01"), None);
}

#[test]
fn a_notice_that_comes_back_told_nobody() {
    let (_d, s, t) = waiting(&["in_01"]);
    later(&s, 2 * HOUR);
    send(&s, "p1");
    let apply = |e| s.apply_mail_event(&e, NOW).unwrap().outcome;
    assert_eq!(apply(bounce("n0", "other")), EventOutcome::Unknown);
    assert_eq!(apply(bounce("n1", "p1")), EventOutcome::Applied);
    assert_eq!(apply(bounce("n1", "p1")), EventOutcome::Duplicate);
    later(&s, 2 * DAY);
    assert!(
        lease(&s).is_empty(),
        "a dead address isn't written to daily"
    );
    later(&s, 18 * DAY);
    assert_eq!(answer(&s, &t, "in_01"), None, "so nothing is set aside");
    assert_eq!(send(&s, "p2").news.held, 1);
    // Older than 14 days, and told of just now: one that comes back must still find it waiting.
    later(&s, 2 * DAY);
    assert_eq!(answer(&s, &t, "in_01"), None);
    assert_eq!(apply(bounce("n2", "p2")), EventOutcome::Applied);
    // That it was delivered, too, doesn't make the address a good one.
    let delivered = ProviderEventKind::Delivery {
        recipients: vec!["owner@example.net".into()],
    };
    assert_eq!(apply(event("n3", "p2", delivered)), EventOutcome::Applied);
    later(&s, 4 * DAY);
    assert_eq!(answer(&s, &t, "in_01"), None);
    assert!(lease(&s).is_empty());
    later(&s, DAY);
    assert_eq!(send(&s, "p3").news.held, 1);
    // One may come back for 5 days, and is given 6.
    later(&s, 6 * DAY - HOUR);
    assert_eq!(answer(&s, &t, "in_01"), None);
    later(&s, HOUR);
    assert_eq!(answer(&s, &t, "in_01"), Some(DeliverResponse::SetAside));
}

#[test]
fn a_flood_makes_one_notice_a_day() {
    let (_d, s, _) = waiting(&[]);
    let jo = s.list_mailboxes("a").unwrap().unwrap().remove(0);
    let mut sent = 0;
    for hour in 0..4 * 24 {
        for n in 0..3 {
            let id = format!("in_{:04}", hour * 10 + n);
            accept(&s, &id, &to(&s, &jo, &[JO]));
        }
        later(&s, HOUR);
        for i in lease(&s) {
            sent += 1;
            s.mailbox_notice_sent(&i.notice_id, &format!("p{hour}"))
                .unwrap();
        }
    }
    assert_eq!(sent, 4);
}

#[test]
fn lost_mail_and_a_shut_project_are_told_sooner() {
    let (_d, s, t) = waiting(&["in_01", "in_02"]);
    later(&s, 2 * HOUR);
    assert_eq!(send(&s, "p1").news.lost, 0);
    s.lose_mailbox_copy(&t, "in_01", NOW).unwrap();
    later(&s, 2 * HOUR);
    assert!(lease(&s).is_empty());
    let id = mbx(&s, "a");
    let plane = s.mailbox_plane("a").unwrap().unwrap();
    let plane = s.record_mail_vm(&plane).unwrap().plane;
    s.step_mailbox_plane(&plane, PlaneStep::On).unwrap();
    let plane = s.mailbox_plane("a").unwrap().unwrap();
    for n in 0..14 {
        s.note_probe(&plane, Probed::Silent, NOW + n * 300).unwrap();
    }
    later(&s, 5 * HOUR);
    let news = send(&s, "p2").news;
    assert_eq!((news.lost, news.shut, news.held), (1, true, 0));
    // Shut still: told already.
    later(&s, 2 * DAY);
    assert!(lease(&s).is_empty());
    assert!(s.mailbox_plane_named(&id).unwrap().unwrap().shut);
}

#[test]
fn time_stands_still_for_a_deleted_mailbox_and_revoked_mail() {
    let (_d, s, t) = waiting(&["in_01"]);
    later(&s, 2 * HOUR);
    send(&s, "p1");
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    later(&s, 20 * DAY);
    s.restore_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    later(&s, 2 * HOUR);
    assert_eq!(answer(&s, &t, "in_01"), None, "it begins anew");
    send(&s, "p2");
    later(&s, 15 * DAY);
    assert_eq!(answer(&s, &t, "in_01"), Some(DeliverResponse::SetAside));
    send(&s, "p3");
    s.revoke_mail("a", "", NOW).unwrap();
    later(&s, 40 * DAY);
    assert!(matches!(
        s.mailbox_copy(&t, "in_01").unwrap().unwrap().state,
        MailboxCopyState::SetAside { .. }
    ));
}

#[test]
fn the_owner_sees_pages_and_settles_only_their_own() {
    let (_d, s, t) = waiting(&["in_01", "in_02", "in_03", "in_04"]);
    let page = |after: Option<&str>| s.held_mail("a", None, after, 2, NOW).unwrap().unwrap();
    assert!(page(None).letters.is_empty(), "just accepted");
    for id in ["in_01", "in_02", "in_03", "in_04"] {
        s.hold_mailbox_copy(&t, id, HeldWhy::NoRoom, false, NOW)
            .unwrap();
    }
    let first = page(None);
    let second = page(first.next.as_deref());
    let ids = |p: &HeldPage| p.letters.iter().map(|l| l.id.clone()).collect::<Vec<_>>();
    let all = [ids(&first), ids(&second)].concat();
    let want = |n| format!("{}.in_0{n}", t.mailbox_id);
    assert_eq!(all, [want(1), want(2), want(3), want(4)]);
    assert_eq!(second.next, None);
    assert_eq!(first.letters[0].why, Some(HeldWhy::NoRoom));
    let only = |a| s.held_mail("a", Some(a), None, 9, NOW).unwrap();
    assert_eq!(only("postmaster@a.example").unwrap().letters.len(), 4);
    assert_eq!(only("nobody@a.example"), None);
    // Another project's, with the right ids.
    s.enable_mailboxes("b", "t2", u64::MAX, NOW).unwrap();
    let act = |p, ids: &[String], what| {
        let done = s.settle_held_mail(p, ids, what, "t1", NOW).unwrap();
        done.unwrap()
    };
    assert_eq!(act("b", &all, HeldAction::Delete).done, 0);
    // One deleted, two asked for again: one of them set aside, one twice.
    s.set_mailbox_copy_aside(&t, "in_02", NOW).unwrap();
    assert_eq!(act("a", &all[..1], HeldAction::Delete).done, 1);
    let again = [
        want(1),
        want(2),
        want(3),
        want(3),
        "x".into(),
        "mb-1|w.in_02".into(),
    ];
    let done = act("a", &again, HeldAction::DeliverAgain);
    assert_eq!(done.done, 2);
    assert_eq!(done.not_found.len(), 3);
    assert_eq!(answer(&s, &t, "in_01"), Some(DeliverResponse::Deleted));
    assert_eq!(answer(&s, &t, "in_02"), None);
    let log = s.mailbox_changes("a", 2).unwrap();
    let said: Vec<_> = log
        .iter()
        .map(|e| (e.who.as_str(), e.what.as_str(), e.address.as_str(), e.count))
        .collect();
    assert_eq!(
        said,
        [("t1", "mail_retry", JO, 2), ("t1", "mail_deleted", JO, 1)]
    );
}

#[test]
fn lost_letters_neither_flood_the_log_nor_fall_out_of_it_unseen() {
    let ids: Vec<String> = (10..40).map(|n| format!("in_{n}")).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let (_d, s, t) = waiting(&ids);
    let before = s.mailbox_changes("a", 99).unwrap().len();
    for id in &ids {
        s.lose_mailbox_copy(&t, id, NOW).unwrap();
    }
    let log = s.mailbox_changes("a", 99).unwrap();
    assert_eq!((log.len(), log[0].count), (before + 1, 30));
    let txn = s.db.begin_write().unwrap();
    for _ in 0..Store::MAILBOX_LOG_KEPT {
        let e = super::super::mailbox_plane::entry(NOW + 9, "x", "y");
        Store::log_mailbox_change_in(&txn, &t.mbx_id, e).unwrap();
    }
    txn.commit().unwrap();
    let log = s.mailbox_changes("a", Store::MAILBOX_LOG_KEPT as usize);
    let log = log.unwrap();
    assert_eq!(log.len() as u64, Store::MAILBOX_LOG_KEPT + 1);
    let last = log.last().unwrap();
    assert_eq!((last.what.as_str(), last.count), ("mail_lost", 30));
    assert_eq!(last.at_unix, NOW);
}

#[test]
fn a_letter_found_again_is_not_told_of_as_lost() {
    let ids = ["in_01", "in_02", "in_03", "in_04", "in_05"];
    let (_d, s, t) = waiting(&ids);
    let lose = |id| s.lose_mailbox_copy(&t, id, NOW).unwrap();
    let find = |id| s.found_mailbox_copy(&t, id).unwrap();
    // Found before a notice is made: there is none.
    lose("in_01");
    assert!(find("in_01"));
    assert!(!find("in_01"), "once");
    pass(&s, 600, NOW).unwrap();
    assert!(lease(&s).is_empty());
    // Found when it is made and not sent: that one doesn't go, the next has the other letter only.
    lose("in_01");
    lose("in_02");
    pass(&s, 600, NOW).unwrap();
    assert!(find("in_01"));
    assert!(lease(&s).is_empty());
    pass(&s, 600, NOW).unwrap();
    let l = lease(&s);
    assert_eq!(l[0].news.lost, 1);
    // Lost while it is on its way: for the next.
    lose("in_03");
    s.mailbox_notice_sent(&l[0].notice_id, "p1").unwrap();
    // Told of already: that takes nothing from the one that isn't.
    assert!(find("in_02"));
    lose("in_04");
    later(&s, 6 * HOUR);
    assert_eq!(send(&s, "p2").news.lost, 2);
    // The notice comes back: what was found, before that or after, isn't told of again.
    lose("in_05");
    assert!(find("in_03"));
    s.apply_mail_event(&bounce("n1", "p2"), NOW).unwrap();
    s.apply_mail_event(&bounce("n2", "p1"), NOW).unwrap();
    later(&s, 7 * DAY);
    assert_eq!(send(&s, "p3").news.lost, 2, "in_04 and in_05");
    s.apply_mail_event(&bounce("n3", "p3"), NOW).unwrap();
    assert!(find("in_04") && find("in_05"));
    later(&s, 7 * DAY);
    assert_eq!(send(&s, "p4").news.lost, 0);
}
