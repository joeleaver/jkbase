//! The notices to a letter's writer: which failures make one, that each makes exactly one, whose it
//! is, and that there are never too many.

use super::mail_letters::newer;
use super::mail_personal::{DAY, JO, X, Y, alias, change, ready, suspend, write};
use super::mail_personal_events::{apply, bounce, complaint, own, sent};
use super::mail_send::{NOW, SUFFIX, authorize, event, ok, req, sender};
use super::mailboxes::{FREE, ROOM};
use super::*;
use crate::store::test_support::by;
use jkbase_common::mail_edge::{CheckResponse, EventOutcome, ProviderEvent, ProviderEventKind};

const AL: &str = "al@a.example";
const APPLIED: ReportOutcome = ReportOutcome::Applied;

fn soft(to: &[&str]) -> ProviderEventKind {
    ProviderEventKind::Bounce {
        permanent: false,
        recipients: own(to),
    }
}

fn mailbox(s: &Store, address: &str) -> Mailbox {
    let all = s.list_mailboxes("a").unwrap().unwrap();
    all.into_iter().find(|m| m.address == address).unwrap()
}

/// Every notice of project a in the store, whether it can go or not.
fn all(s: &Store) -> Vec<LetterNotice> {
    let txn = s.db.begin_read().unwrap();
    let t = txn.open_table(MAIL_GLOBAL).unwrap();
    t.range("letter_notice:a:".."letter_notice:a;")
        .unwrap()
        .map(|e| serde_json::from_slice(e.unwrap().1.value()).unwrap())
        .collect()
}

/// By recipient.
fn told(s: &Store) -> Vec<(String, LetterFailure)> {
    let mut told: Vec<_> = all(s).into_iter().map(|n| (n.recipient, n.why)).collect();
    told.sort_by(|a, b| a.0.cmp(&b.0));
    told
}

fn each(why: LetterFailure, to: &[&str]) -> Vec<(String, LetterFailure)> {
    to.iter().map(|r| (r.to_string(), why)).collect()
}

/// By the address of the mailbox each goes to.
fn due(s: &Store) -> Vec<(String, usize)> {
    let w = s.letter_notices("a").unwrap().unwrap();
    w.of.into_iter().map(|(m, n)| (m.address, n)).collect()
}

fn letter(s: &Store, to: &[&str], now: u64) -> String {
    ok(write(s, JO, to, now)).send_id
}

#[test]
fn a_letter_that_never_goes_is_told_once_for_each_recipient() {
    let (_d, s, _) = ready();
    let id = letter(&s, &[X, Y], NOW);
    assert_eq!(all(&s), []);
    assert_eq!(s.letter_notice_projects().unwrap(), Vec::<String>::new());
    let r = s.fail_mail_send(&id, None, "expired", NOW + DAY).unwrap();
    assert_eq!(r, APPLIED);
    assert_eq!(told(&s), each(LetterFailure::NotSent, &[X, Y]));
    for n in all(&s) {
        assert_eq!(n.mailbox, mailbox(&s, JO).id);
        assert_eq!((n.from.as_str(), n.more), (JO, 0));
        assert_eq!((n.written_unix, n.at_unix), (NOW, NOW + DAY));
        assert_eq!(n.said.as_deref(), Some("expired"));
    }
    assert_eq!(s.letter_notice_projects().unwrap(), ["a"]);
    assert_eq!(due(&s), [(JO.to_string(), 2)]);
    // The edge repeats a report whose answer it lost, also after the notices are gone.
    let r = s.fail_mail_send(&id, None, "expired", NOW + DAY).unwrap();
    assert_eq!(r, ReportOutcome::AlreadyDone);
    assert_eq!(all(&s).len(), 2);
    for n in all(&s) {
        s.letter_notice_delivered("a", &n).unwrap();
        s.letter_notice_delivered("a", &n).unwrap();
    }
    s.fail_mail_send(&id, None, "expired", NOW + DAY).unwrap();
    assert_eq!(all(&s), []);
}

/// What the provider still takes back after it took the letter.
#[test]
fn a_letter_that_comes_back_is_told_once_whatever_comes_after() {
    let (_d, s, _) = ready();
    sent(&s, &[X, Y], "p1", NOW);
    apply(&s, "n1", "p1", soft(&["X@D.example"]), NOW);
    assert_eq!(told(&s), each(LetterFailure::SentBack, &[X]));
    apply(&s, "n1", "p1", soft(&[X]), NOW);
    apply(&s, "n2", "p1", soft(&[X]), NOW);
    apply(&s, "n3", "p1", bounce(&[X]), NOW);
    assert_eq!(told(&s), each(LetterFailure::SentBack, &[X]));
    // One after another, and all together.
    apply(&s, "n4", "p1", bounce(&[X, Y, Y]), NOW);
    apply(&s, "n5", "p1", ProviderEventKind::Reject, NOW);
    let both = [
        (X.into(), LetterFailure::SentBack),
        (Y.into(), LetterFailure::Bounced),
    ];
    assert_eq!(told(&s), both);

    sent(&s, &[X, Y], "p2", NOW);
    apply(&s, "n6", "p2", ProviderEventKind::Reject, NOW);
    apply(&s, "n7", "p2", bounce(&[X]), NOW);
    assert_eq!(all(&s).len(), 4);
}

#[test]
fn what_is_no_failure_of_this_letter_tells_nobody() {
    let (_d, s, _) = ready();
    sent(&s, &[X], "p1", NOW);
    apply(&s, "n1", "p1", complaint(&[X]), NOW);
    let to = || own(&[X]);
    apply(
        &s,
        "n2",
        "p1",
        ProviderEventKind::Delivery { recipients: to() },
        NOW,
    );
    let late = ProviderEventKind::DeliveryDelay { recipients: to() };
    apply(&s, "n3", "p1", late, NOW);
    // Of somebody it didn't go to, and of no letter at all.
    apply(&s, "n4", "p1", bounce(&[Y, "", "no address"]), NOW);
    let r = apply(&s, "n5", "p9", bounce(&[X]), NOW);
    assert_eq!(r.outcome, EventOutcome::Unknown);
    // The writer's own server still has this one.
    let id = letter(&s, &[X], NOW);
    s.release_mail_send(&id, NOW).unwrap();
    s.fail_mail_send(&id, None, "expired", NOW).unwrap();
    s.fail_mail_send("no such send", None, "expired", NOW)
        .unwrap();
    assert_eq!(all(&s), []);
}

#[test]
fn an_apps_mail_makes_none() {
    let (_d, s, key) = ready();
    let app = |to: &[&str]| ok(authorize(&s, &req(&key, "app@a.example", to))).send_id;
    let id = app(&[X]);
    s.submitted_mail_send(&id, X, "p1", NOW).unwrap();
    apply(&s, "n0", "p1", soft(&[X]), NOW);
    apply(&s, "n1", "p1", ProviderEventKind::Reject, NOW);
    let before = app(&[X]);
    apply(&s, "n2", "p1", bounce(&[X]), NOW);
    s.fail_mail_send(&app(&[Y]), None, "expired", NOW).unwrap();
    s.check_mail_send(&before, SUFFIX, NOW).unwrap();
    assert_eq!(s.get_mail_send(&before).unwrap().unwrap().suppressed, [X]);
    assert_eq!(all(&s), []);
    let r = s.get_mail_send(&id).unwrap().unwrap();
    assert_eq!(Vec::from_iter(r.outcomes), ["bounce:x@d.example"]);
}

#[test]
fn a_recipient_taken_off_is_told() {
    let (_d, s, _) = ready();
    let id = letter(&s, &[X, Y], NOW);
    for pid in ["p1", "p2", "p3"] {
        sent(&s, &[X], pid, NOW);
        apply(&s, pid, pid, bounce(&[X]), NOW);
    }
    let bounced = all(&s).len();
    assert_eq!(bounced, 3);
    let c = s.check_mail_send(&id, SUFFIX, NOW).unwrap();
    assert_eq!(
        c,
        CheckResponse::Proceed {
            recipients: own(&[Y])
        }
    );
    s.check_mail_send(&id, SUFFIX, NOW).unwrap();
    let mut off = all(&s);
    off.retain(|n| n.why == LetterFailure::TakenOff);
    assert_eq!((off.len(), off[0].recipient.as_str()), (1, X));
    // The rest expires: X was told.
    s.fail_mail_send(&id, None, "expired", NOW).unwrap();
    assert_eq!(all(&s).len(), bounced + 2);
}

/// The record of a letter that only a newer build understands keeps every byte of its own.
#[test]
fn a_newer_builds_letter_is_told_and_left_as_it_is() {
    let (_d, s, _) = ready();
    let id = letter(&s, &[X, Y], NOW);
    sent(&s, &[X], "p1", NOW);
    let of = |id: &str| -> serde_json::Value {
        let txn = s.db.begin_read().unwrap();
        let row = txn.open_table(MAIL_SENDS).unwrap().get(id).unwrap();
        serde_json::from_slice(row.unwrap().value()).unwrap()
    };
    newer(&s, MAIL_SENDS, &id, "state");
    // And what it says of it.
    let mut row = of(&id);
    row["until"] = 7.into();
    let txn = s.db.begin_write().unwrap();
    let row = serde_json::to_vec(&row).unwrap();
    (txn.open_table(MAIL_SENDS).unwrap())
        .insert(id.as_str(), row.as_slice())
        .unwrap();
    txn.commit().unwrap();
    let was = of(&id);
    for _ in 0..2 {
        let r = s.fail_mail_send(&id, None, "expired", NOW + DAY).unwrap();
        assert_eq!(r, ReportOutcome::Rejected);
        assert_eq!(told(&s), each(LetterFailure::Unsure, &[X, Y]));
    }
    let mut is = of(&id);
    is["outcomes"] = was["outcomes"].clone();
    assert_eq!(is, was);

    // The same for one that has gone, and comes back.
    let gone = s.list_mail_sends("a", 9, false).unwrap();
    let gone = gone.iter().find(|r| !r.sent.is_empty()).unwrap();
    newer(&s, MAIL_SENDS, &gone.send_id, "state");
    let was = of(&gone.send_id);
    apply(&s, "n1", "p1", bounce(&[X]), NOW);
    let mut is = of(&gone.send_id);
    assert_ne!(is, was);
    is["outcomes"] = was["outcomes"].clone();
    assert_eq!(is, was);
    assert_eq!(all(&s).len(), 3);
}

/// The mark is jkbase's own, and the owner's log is of what the provider said.
#[test]
fn the_owners_log_doesnt_show_the_marks() {
    let (_d, s, _) = ready();
    let id = sent(&s, &[X], "p1", NOW);
    apply(&s, "n1", "p1", bounce(&[X]), NOW);
    let r = s.get_mail_send(&id).unwrap().unwrap();
    assert_eq!(r.outcomes.len(), 2);
    assert_eq!(provider_outcomes(r.outcomes), ["bounce:x@d.example"]);
}

#[test]
fn the_other_sides_words_are_kept_plain_and_short() {
    let (_d, s, _) = ready();
    sent(&s, &[X, Y], "p1", NOW);
    let mut ev: ProviderEvent = event("n1", "p1", bounce(&[X, Y]));
    let words = format!(
        "550 no\r\nBcc: {Y}\r\n\r\nsee https://evil.example/ {}",
        "x ".repeat(900)
    );
    ev.said.insert("X@D.example".into(), words);
    ev.said.insert(Y.into(), "\r\n\u{202e}".into());
    ev.said
        .insert("al@a.example".into(), "not about this letter".into());
    s.apply_mail_event(&ev, NOW).unwrap();
    let mut said: Vec<_> = all(&s).into_iter().map(|n| (n.recipient, n.said)).collect();
    said.sort();
    let x = said[0].1.clone().unwrap();
    assert!(
        x.starts_with("550 no Bcc: y@d.example see [link] x x"),
        "{x}"
    );
    assert!(x.len() <= LETTER_NOTICE_SAID_MAX);
    assert_eq!(said[1], (Y.to_string(), Some("?".into())));
}

/// Only the mailbox's own id counts: never who has the address now.
#[test]
fn an_address_that_moves_takes_no_notice_along() {
    let (_d, s, _) = ready();
    change(&s, JO, alias(&["sales@a.example"], &[]));
    let id = ok(write(&s, "sales@a.example", &[X], NOW)).send_id;
    s.submitted_personal_send(&id, &[X], "p1", NOW).unwrap();
    change(&s, JO, alias(&[], &["sales@a.example"]));
    change(&s, AL, alias(&["sales@a.example"], &[]));
    apply(&s, "n1", "p1", bounce(&[X]), NOW);
    assert_eq!(due(&s), [(JO.to_string(), 1)]);
    assert_eq!(all(&s)[0].from, "sales@a.example");
}

#[test]
fn a_mailbox_that_is_away_keeps_its_notices_and_one_that_is_gone_doesnt() {
    let (_d, s, _) = ready();
    let id = letter(&s, &[X], NOW);
    s.fail_mail_send(&id, None, "expired", NOW).unwrap();
    change(&s, JO, suspend(true));
    assert_eq!(due(&s), [(JO.to_string(), 1)], "it still gets mail");
    let jo = mailbox(&s, JO).id;
    let plane = s.mailbox_plane("a").unwrap().unwrap().mbx_id;
    assert!(s.mailbox_room(&plane, &jo).unwrap().is_some());
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    assert_eq!(due(&s), []);
    assert_eq!(s.mailbox_room(&plane, &jo).unwrap(), None);
    assert_eq!(all(&s).len(), 1, "it may come back");
    let due_at = NOW + Store::MAILBOX_KEPT_SECS;
    assert_eq!(
        s.purge_mailbox(&plane, &jo, due_at).unwrap(),
        MailboxPurge::Done
    );
    // Somebody else gets the address.
    let new = s.add_mailbox("a", by("t1"), JO, None, FREE, due_at);
    assert_ne!(new.unwrap().unwrap().id, jo);
    assert_eq!(due(&s), []);
    assert_eq!(all(&s), []);
}

/// The row that may be the mailbox can't be read: no reason to throw anything away.
#[test]
fn an_unreadable_mailbox_loses_none() {
    let (_d, s, _) = ready();
    let id = letter(&s, &[X], NOW);
    s.fail_mail_send(&id, None, "expired", NOW).unwrap();
    super::mailboxes::spoil(&s, JO, b"{");
    assert_eq!(due(&s), []);
    assert_eq!(all(&s).len(), 1);
}

#[test]
fn a_flood_is_counted() {
    let (_d, s, _) = ready();
    let fail = |n: std::ops::Range<usize>, now: u64| {
        for i in n {
            let id = letter(&s, &[X, Y], now);
            let why = format!("reason {i}");
            s.fail_mail_send(&id, None, &why, now).unwrap();
        }
    };
    fail(0..50, NOW);
    assert_eq!(all(&s).len(), LETTER_NOTICES_WAITING);
    assert!(all(&s).iter().all(|n| n.more == 0));
    fail(50..52, NOW + 1);
    let is = all(&s);
    assert_eq!(is.len(), LETTER_NOTICES_WAITING + 1);
    let last = is.last().unwrap().clone();
    assert_eq!(
        (last.more, last.written_unix, last.at_unix),
        (4, NOW + 1, NOW + 1)
    );
    assert_eq!((last.recipient.as_str(), last.from.as_str()), ("", ""));
    // A colleague has room of its own.
    let al = ok(write(&s, AL, &[X], NOW)).send_id;
    s.fail_mail_send(&al, None, "expired", NOW).unwrap();
    assert_eq!(
        all(&s).iter().filter(|n| n.more == 0).count(),
        LETTER_NOTICES_WAITING + 1
    );
    // Those counted while it was on its way are another letter.
    let (plane, jo) = (s.mailbox_plane("a").unwrap().unwrap(), mailbox(&s, JO).id);
    let off = s.next_letter_notice(&plane, &jo, None).unwrap();
    assert_eq!(off, None, "the mail server isn't on");
    super::mail_letter_notice_loop::run(&s, "a");
    let next = |after: &LetterNotice| {
        let after = after.place();
        let next = s.next_letter_notice(&plane, &jo, Some(&after)).unwrap();
        next.map(|(_, n)| n)
    };
    let one_by_one = is[..LETTER_NOTICES_WAITING].last().unwrap();
    let told = next(one_by_one).unwrap();
    assert!(told.closed);
    assert_eq!((told.more, &told.id), (4, &last.id));
    fail(52..53, NOW + 2);
    // It has to go again: as the same letter, whatever failed since.
    assert_eq!(next(one_by_one).as_ref(), Some(&told));
    // And while it waits, the next count isn't final: there are never more than two.
    assert_eq!(next(&told).as_ref(), Some(&is[0]));
    assert_eq!(s.close_letter_notice("a", &last).unwrap(), None);
    let counts = || Vec::from_iter(all(&s).into_iter().filter(|n| n.more > 0));
    let left = counts().pop().unwrap();
    assert_eq!(counts(), [told.clone(), left.clone()]);
    assert_eq!(left.more, 2);
    assert_ne!(left.id, told.id);
    s.letter_notice_delivered("a", &told).unwrap();
    s.letter_notice_delivered("a", &told).unwrap();
    assert_eq!(counts(), std::slice::from_ref(&left));
    let left = next(one_by_one).unwrap();
    s.letter_notice_delivered("a", &left).unwrap();
    assert_eq!(counts(), []);
}

#[test]
fn notices_end_with_the_send_log_and_with_the_project() {
    let (_d, s, _) = ready();
    sender(&s, "ab", "t1", "ab.example");
    let id = letter(&s, &[X], NOW);
    s.fail_mail_send(&id, None, "expired", NOW).unwrap();
    // One of another project whose name begins alike.
    let txn = s.db.begin_write().unwrap();
    let row = serde_json::to_vec(&all(&s)[0]).unwrap();
    {
        let mut t = txn.open_table(MAIL_GLOBAL).unwrap();
        t.insert("letter_notice:ab:m:1:x", row.as_slice()).unwrap();
        t.insert("letter_notice:ab:m:2:x", &b"a newer build's"[..])
            .unwrap();
        t.insert("letter_notices", &b"not one"[..]).unwrap();
    }
    txn.commit().unwrap();
    let keys = || {
        let txn = s.db.begin_read().unwrap();
        let t = txn.open_table(MAIL_GLOBAL).unwrap();
        t.range("letter_notice".."letter_notice~").unwrap().count()
    };
    assert_eq!(s.letter_notice_projects().unwrap(), ["a", "ab"]);
    s.gc_mail_ledger(NOW + 30 * DAY).unwrap();
    assert_eq!(keys(), 4);
    s.delete_mail_outbound("a").unwrap();
    assert_eq!(all(&s), []);
    assert_eq!(keys(), 3);
    s.gc_mail_ledger(NOW + 30 * DAY + 1).unwrap();
    assert_eq!(keys(), 2, "what can't be read stays");
}

/// A project deleted by a build that knows no notices, and made again under the same name.
#[test]
fn another_project_of_the_same_name_gets_none() {
    let (_d, s, _) = ready();
    let id = letter(&s, &[X], NOW);
    s.fail_mail_send(&id, None, "expired", NOW).unwrap();
    s.delete_mailbox_plane("a", NOW).unwrap();
    assert!(s.letter_notices("a").unwrap().is_none());
    s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap();
    let new = s.add_mailbox("a", by("t1"), JO, None, FREE, NOW);
    new.unwrap().unwrap();
    assert_eq!(due(&s), []);
    assert_eq!(all(&s), []);
}
