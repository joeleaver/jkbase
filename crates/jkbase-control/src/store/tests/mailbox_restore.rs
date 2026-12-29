//! The hold on a plane whose disk was put back: what opens it, what it forbids, and that whoever says
//! it again loses nothing.

use super::mailbox_held::{accept, target, to};
use super::mailboxes::{FREE, NOW, ROOM, two};
use super::*;
use crate::store::test_support::by;

const JO: &str = "jo@a.example";
const TAKEN: u64 = NOW - 100;

pub(super) fn plane(s: &Store) -> MailboxPlane {
    s.mailbox_plane("a").unwrap().unwrap()
}

fn hold(s: &Store, restored_at: u64) -> MailboxPlane {
    let mbx = plane(s).mbx_id;
    let said = s.hold_restored_mail("a", &mbx, restored_at, TAKEN, NOW);
    match said.unwrap() {
        RestoreHold::Held(p) => p,
        RestoreHold::Through(p) => panic!("{p:?}"),
    }
}

/// `n` letters, `q0` and on.
fn letters(n: usize) -> Vec<CancelledLetter> {
    (0..n).map(|n| letter(&format!("q{n}"))).collect()
}

fn list(s: &Store, letters: &[CancelledLetter]) -> Restore {
    s.list_cancelled_mail(&plane(s), letters, NOW)
        .unwrap()
        .unwrap();
    restore(s)
}

/// `a` served, and its disk was then restored.
pub(super) fn held() -> (tempfile::TempDir, Store) {
    let (d, s) = two();
    let seen = s.record_mail_vm(&plane(&s)).unwrap().plane;
    s.step_mailbox_plane(&seen, PlaneStep::On).unwrap().unwrap();
    assert_eq!(hold(&s, 1).state, PlaneState::Starting);
    (d, s)
}

fn letter(id: &str) -> CancelledLetter {
    CancelledLetter {
        id: id.into(),
        to: vec!["x@else.example".into()],
        ..Default::default()
    }
}

pub(super) fn restore(s: &Store) -> Restore {
    plane(s).restore.unwrap()
}

#[test]
fn only_the_end_of_the_hold_opens_it() {
    let (_d, s) = held();
    let seen = plane(&s);
    s.mail_vm_may_run("a").expect("for the restore itself");
    assert!(s.step_mailbox_plane(&seen, PlaneStep::On).is_err());
    assert!(matches!(
        s.begin_mail_upgrade(&seen, true, NOW).unwrap(),
        UpgradeBegin::NotOn(PlaneState::Starting)
    ));
    let failed = PlaneStep::Failed("x");
    let failed = s.step_mailbox_plane(&seen, failed).unwrap().unwrap();
    assert!(failed.in_restore() && s.mail_restore_through(&failed, NOW).is_err());
    let again = s.step_mailbox_plane(&failed, PlaneStep::Starting).unwrap();
    let on = s.mail_restore_through(&again.unwrap(), NOW).unwrap();
    let on = on.unwrap();
    assert!(on.state == PlaneState::On && !on.in_restore());
    assert_eq!(s.mail_restore_through(&on, NOW).unwrap(), None, "once");
}

/// Revoked in the middle, approved and enabled again.
#[test]
fn a_revocation_doesnt_end_the_hold() {
    let (_d, s) = held();
    let seen = plane(&s);
    s.revoke_mail("a", "", NOW).unwrap();
    assert_eq!(s.mail_restore_through(&seen, NOW).unwrap(), None);
    assert!(s.mail_restore_through(&plane(&s), NOW).is_err());
    s.approve_mail("a", "", NOW).unwrap();
    s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap();
    let p = plane(&s);
    assert!(p.state == PlaneState::Starting && p.in_restore());
    // One that is off when its disk comes back isn't switched on by that.
    s.revoke_mail("a", "", NOW).unwrap();
    let p = hold(&s, 2);
    assert!(p.state == PlaneState::Revoked && p.in_restore() && p.had_disk());
}

#[test]
fn said_again_it_keeps_its_lists_and_another_restore_has_its_own() {
    let (_d, s) = held();
    let seen = plane(&s);
    s.list_cancelled_mail(&seen, &[letter("q1")], NOW).unwrap();
    s.list_remade_mailboxes(&seen, &["mb".into(), "mb".into()])
        .unwrap();
    assert_eq!(hold(&s, 1), plane(&s));
    let r = restore(&s);
    assert_eq!((r.cancelled.len(), r.remade.len()), (1, 1));

    let old = plane(&s);
    let new = hold(&s, 2);
    assert!(restore(&s).cancelled.is_empty());
    assert_ne!(old.state_seq, new.state_seq);
    // Even with the same number: a driver of the restore before has no say in this one.
    let late = MailboxPlane {
        state_seq: new.state_seq,
        ..old
    };
    assert_eq!(s.mail_restore_through(&late, NOW).unwrap(), None);
    assert_eq!(
        s.list_cancelled_mail(&late, &[letter("q")], NOW).unwrap(),
        None
    );
}

#[test]
fn what_a_guest_lists_is_bounded() {
    let (_d, s) = held();
    let many = letters(Store::CANCELLED_AT_ONCE + 1);
    let seen = plane(&s);
    assert!(
        s.list_cancelled_mail(&seen, &many, NOW).is_err(),
        "uncountable"
    );
    assert_eq!(plane(&s), seen);

    let long = |id: &str| CancelledLetter {
        id: id.into(),
        to: vec!["\"é\u{1b}".repeat(500); 50],
        to_more: 2,
        from: Some("\"é\u{1b}".repeat(500)),
        queued_unix: Some(u64::MAX),
        cancelled_unix: None,
    };
    let l = &list(&s, &[long("q1")]).cancelled[0];
    assert_eq!((l.to.len(), l.to_more), (10, 42));
    assert_eq!(l.to[0], "\"é".repeat(50));
    assert_eq!(l.from, Some("\"é".repeat(50)));
    assert_eq!(l.queued_unix, Some(u64::MAX));
    let many: Vec<_> = (0..500).map(|n| long(&format!("r{n}"))).collect();
    for portion in many.chunks(Store::CANCELLED_AT_ONCE) {
        list(&s, portion);
    }
    let r = restore(&s);
    let bytes = serde_json::to_vec(&r).unwrap().len();
    assert!(bytes < 21 << 10, "{bytes} read at every RCPT");
    assert_eq!(r.cancelled.len() as u64 + r.cancelled_more, 501);
}

/// In the list or counted, and once: killed after any portion was listed, with any of it cancelled,
/// what is left comes again, divided anew.
#[test]
fn every_cancelled_letter_is_listed_or_counted_once() {
    const AT_ONCE: usize = Store::CANCELLED_AT_ONCE;
    let (_d, s) = held();
    let mut queue = letters(4 * Store::CANCELLED_LISTED + 7);
    let (all, mut portions) = (queue.len() as u64, 0);
    while !queue.is_empty() {
        portions += 1;
        let first = queue.len().min(AT_ONCE);
        list(&s, &queue[..first]);
        // Killed: every third of them stays. The next portion is cut short, and the one after has
        // the rest of this one.
        let left: Vec<_> = queue.drain(..first).step_by(3).collect();
        if left.len() > 1 {
            let (one, two) = left.split_at(left.len() / 2);
            list(&s, one);
            queue.splice(..0, two.iter().cloned());
        }
    }
    let r = restore(&s);
    assert!(portions > 5);
    assert_eq!(r.cancelled.len(), Store::CANCELLED_LISTED);
    assert_eq!(r.cancelled.len() as u64 + r.cancelled_more, all);
    let on = s.mail_restore_through(&plane(&s), NOW).unwrap().unwrap();
    let r2 = on.restore.unwrap();
    assert!(r2.cancelled_marks.is_empty() && !r.cancelled_marks.is_empty());
    assert_eq!(
        (r2.cancelled, r2.cancelled_more),
        (r.cancelled, r.cancelled_more)
    );
}

/// A letter to one of ours too, when the queue is dropped or that mailbox deleted before the next try.
#[test]
fn one_that_comes_again_for_more_people_is_listed_for_them() {
    let (_d, s) = held();
    let to = |to: &[&str]| CancelledLetter {
        to: to.iter().map(|a| a.to_string()).collect(),
        ..letter("both")
    };
    list(&s, &[to(&["friend@else.example"])]);
    let more = to(&["friend@else.example", "jo@a.example"]);
    let r = list(&s, std::slice::from_ref(&more));
    assert_eq!((&r.cancelled[0].to, r.cancelled[0].to_more), (&more.to, 0));
    // The same again, or a part of it, after a kill.
    assert_eq!(list(&s, &[more.clone(), more]), r);
    assert_eq!(list(&s, &[to(&["jo@a.example"])]), r);
    assert_eq!((r.cancelled.len(), r.cancelled_more), (1, 0));
}

#[test]
fn people_added_beyond_the_limits_are_counted() {
    let (_d, s) = held();
    let to = |n: usize| CancelledLetter {
        to: (0..n).map(|n| format!("{n:02}@else.example")).collect(),
        ..letter("many")
    };
    list(&s, &[to(9)]);
    let r = list(&s, &[to(13)]);
    assert_eq!((r.cancelled[0].to.len(), r.cancelled[0].to_more), (10, 3));
    assert_eq!(list(&s, &[to(13)]), r);
    assert_eq!(list(&s, &[to(2)]), r);

    // No room for the name: the row stays small, and the count tells.
    let (_d, s) = held();
    list(&s, &[to(1)]);
    let long = |n| CancelledLetter {
        to: vec!["x".repeat(100); 10],
        ..letter(&format!("long{n}"))
    };
    let long: Vec<_> = (0..40).map(long).collect();
    let r = list(&s, &long);
    assert!(r.cancelled_more > 0);
    let has: usize = r
        .cancelled
        .iter()
        .map(|l| serde_json::to_vec(l).unwrap().len())
        .sum();
    let room = Store::CANCELLED_BYTES - has;
    let fit = room / 103;
    let several = CancelledLetter {
        to: (0..10).map(|n| format!("{n}{}", "y".repeat(99))).collect(),
        ..letter("many")
    };
    let r = list(&s, std::slice::from_ref(&several));
    let l = &r.cancelled[0];
    assert!(fit < 10 && l.to.len() <= 1 + fit, "{room}: {l:?}");
    assert_eq!(l.to.len() as u64 + l.to_more, 11);
    assert_eq!(list(&s, &[several]), r);
}

/// By the host's clock, whatever the caller says, and the first time it was listed.
#[test]
fn each_letter_tells_when_it_was_cancelled() {
    let (_d, s) = held();
    let said = CancelledLetter {
        cancelled_unix: Some(1),
        ..letter("q1")
    };
    let at = |letters: &[CancelledLetter], now| {
        s.list_cancelled_mail(&plane(&s), letters, now).unwrap();
        let listed = restore(&s).cancelled.into_iter();
        listed.map(|l| l.cancelled_unix).collect::<Vec<_>>()
    };
    assert_eq!(at(std::slice::from_ref(&said), NOW), [Some(NOW)]);
    let both = [Some(NOW), Some(NOW + 9)];
    assert_eq!(at(&[said, letter("q2")], NOW + 9), both);
}

/// One that the VM won't let go comes in every portion, with others that are gone after it.
#[test]
fn a_letter_that_stays_and_stays_is_counted_once() {
    const NEW: usize = Store::CANCELLED_AT_ONCE - 1;
    let (_d, s) = held();
    let all = letters(Store::CANCELLED_LISTED + 6 * NEW + 1);
    let (listed, rest) = all.split_at(Store::CANCELLED_LISTED);
    listed
        .chunks(Store::CANCELLED_AT_ONCE)
        .for_each(|some| drop(list(&s, some)));
    for some in rest[1..].chunks(NEW) {
        list(&s, &[&rest[..1], some].concat());
    }
    assert_eq!(restore(&s).cancelled_more, rest.len() as u64);
}

/// A list from before they were kept.
#[test]
fn a_letter_without_a_writer_is_still_read() {
    let old = serde_json::json!({"id": "q1", "to": ["x@else.example"]});
    let read: CancelledLetter = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(read, letter("q1"));
    assert_eq!(serde_json::to_value(read).unwrap(), old);
}

#[test]
fn letters_whose_ids_look_the_same_are_all_listed() {
    let (_d, s) = held();
    let long = "x".repeat(200);
    let ids = ["q1", "q\n1", &long, &format!("{long}y")];
    let r = list(&s, &ids.map(letter));
    assert_eq!((r.cancelled.len(), r.cancelled_more), (4, 0));
    assert_eq!(r.cancelled[0].id, "q1");
    assert!(r.cancelled[1].id.starts_with("q1~"));
    assert_eq!(list(&s, &ids.map(letter)), r, "and once");
}

/// An upgrade may have begun since, and must keep its record.
#[test]
fn one_that_is_through_is_never_held_again() {
    let (_d, s) = held();
    let on = s.mail_restore_through(&plane(&s), NOW).unwrap().unwrap();
    s.begin_mail_upgrade(&on, false, NOW).unwrap();
    let before = plane(&s);
    assert!(before.in_upgrade());
    let said = s.hold_restored_mail("a", &before.mbx_id, 1, TAKEN, NOW + 1);
    assert_eq!(said.unwrap(), RestoreHold::Through(before.clone()));
    assert_eq!(plane(&s), before);
}

#[test]
fn a_new_restore_has_a_number_of_its_own() {
    let (_d, s) = two();
    assert_eq!(plane(&s).next_restored_at(7), 7);
    let p = hold(&s, 7);
    assert_eq!([6, 7, 9].map(|now| p.next_restored_at(now)), [8, 8, 9]);
}

/// Its row may be from before the plane ever served.
#[test]
fn an_empty_disk_never_takes_the_place_of_a_restored_one() {
    let (_d, s) = two();
    let new = plane(&s);
    assert!(!new.had_disk() && !new.vm_recorded);
    let p = hold(&s, 1);
    assert!(p.had_disk() && p.vm_recorded);
}

/// What it kept is deleted by its record: without one it would lie there for ever.
#[test]
fn an_upgrade_of_the_disk_before_is_over_and_its_copy_still_known() {
    use UpgradeMove as M;
    let kept_until = NOW + UPGRADE_COPY_KEPT_SECS;
    let all = [M::Copy, M::Try { copy_ino: 5 }, M::Proven { now: NOW - 9 }];
    for (steps, until) in [
        (&all[..0], kept_until),
        (&all[..1], kept_until),
        (&all[..2], kept_until),
        (&all[..], kept_until - 9),
        (&[M::Back("x")], kept_until),
    ] {
        let (_d, s) = two();
        let seen = s.record_mail_vm(&plane(&s)).unwrap().plane;
        let on = s.step_mailbox_plane(&seen, PlaneStep::On).unwrap().unwrap();
        s.begin_mail_upgrade(&on, false, NOW).unwrap();
        for step in steps {
            s.step_mail_upgrade(&plane(&s), *step).unwrap().unwrap();
        }
        let p = hold(&s, 1);
        assert!(!p.in_upgrade() && p.state == PlaneState::Starting);
        s.mail_vm_may_run("a").unwrap();
        let u = p.upgrade.as_ref().unwrap();
        assert_eq!(
            (u.step, u.kept_until_unix),
            (UpgradeStep::Kept, Some(until))
        );
        assert!(s.mail_upgrade_copy_gone(&p).unwrap());
    }
}

/// Months in a hold use up nothing of a letter's time.
#[test]
fn mail_that_waits_grows_no_older_in_the_hold() {
    const DAY: u64 = 24 * 3600;
    let (_d, s) = held();
    let jo = s.add_mailbox("a", by("t1"), JO, None, FREE, NOW);
    let jo = jo.unwrap().unwrap();
    let t = target(&s, &jo);
    s.mailbox_applied(&t.mbx_id, &jo.id, jo.revision, "7")
        .unwrap();
    accept(&s, "in_1", &to(&s, &jo, &[JO]));
    let count = || s.mailbox_copy(&t, "in_1").unwrap().unwrap().count;
    let days = |n| {
        for _ in 0..n * 24 {
            s.mailbox_time_passed(DAY / 24).unwrap();
        }
        s.age_mailbox_copies(&t.mbx_id, NOW).unwrap()
    };
    assert_eq!((days(20), count()), (Aged::default(), None));
    s.mail_restore_through(&plane(&s), NOW).unwrap().unwrap();
    days(0);
    assert_eq!(count().unwrap().from, 20 * DAY, "from the end of the hold");
    // In the next one it stops again.
    days(1);
    hold(&s, 2);
    days(1);
    assert_eq!(count(), None);
}

#[test]
fn only_the_plane_the_disk_is_of_is_held() {
    let (_d, s) = two();
    let b = s.mailbox_plane("b").unwrap().unwrap().mbx_id;
    for (project, mbx) in [("a", b.as_str()), ("nobody", b.as_str())] {
        assert!(s.hold_restored_mail(project, mbx, 1, TAKEN, NOW).is_err());
    }
    assert!(plane(&s).restore.is_none());
}

/// Store and disk may both be from before an undelete.
#[test]
fn no_mailbox_is_purged_in_the_hold_nor_soon_after() {
    let (_d, s) = held();
    let mbx = plane(&s).mbx_id;
    let jo = s.add_mailbox("a", by("t1"), JO, None, FREE, NOW);
    let jo = jo.unwrap().unwrap();
    let gone = s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    let due = NOW + Store::MAILBOX_KEPT_SECS;
    let purge = |now| s.purge_mailbox(&mbx, &jo.id, now).unwrap();
    assert_eq!(purge(due), MailboxPurge::NotDue);
    assert_eq!(plane(&s).purge_unix(&gone), None, "nobody can say");
    let through = due + 5;
    s.mail_restore_through(&plane(&s), through)
        .unwrap()
        .unwrap();
    let later = through + Store::MAILBOX_KEPT_SECS;
    assert_eq!(plane(&s).purge_unix(&gone), Some(later));
    assert_eq!(purge(later - 1), MailboxPurge::NotDue);
    let back = s.restore_mailbox("a", by("t1"), JO, later - 1).unwrap();
    assert_eq!(back.unwrap().undeleted, gone.deleted_unix);
    // A deletion of after counts by itself.
    let again = s.delete_mailbox("a", by("t1"), JO, later).unwrap().unwrap();
    let due = plane(&s).purge_unix(&again);
    assert_eq!(due, Some(later + Store::MAILBOX_KEPT_SECS));
}

/// What isn't purged can come back, however old the deletion.
#[test]
fn a_mailbox_long_deleted_comes_back_in_the_hold() {
    let (_d, s) = held();
    s.add_mailbox("a", by("t1"), JO, None, FREE, NOW)
        .unwrap()
        .unwrap();
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    let late = NOW + 9 * Store::MAILBOX_KEPT_SECS;
    let back = s.restore_mailbox("a", by("t1"), JO, late).unwrap();
    assert_eq!(back.unwrap().state, MailboxState::Active);
}

/// Nor a mailbox whose row this build may not write.
#[test]
fn a_mailbox_with_a_newer_versions_password_is_kept_as_long() {
    let (_d, s) = held();
    s.add_mailbox("a", by("t1"), JO, None, FREE, NOW)
        .unwrap()
        .unwrap();
    let gone = s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    let mut row = serde_json::to_value(&gone).unwrap();
    row["passwords"] = serde_json::json!([{"tag": "t", "name": "n", "state": "newer"}]);
    let key = format!("{}|{JO}", plane(&s).mbx_id);
    let txn = s.db.begin_write().unwrap();
    let bytes = row.to_string();
    txn.open_table(MAILBOXES)
        .unwrap()
        .insert(key.as_str(), bytes.as_bytes())
        .unwrap();
    txn.commit().unwrap();
    let through = NOW + 9 * Store::MAILBOX_KEPT_SECS;
    s.mail_restore_through(&plane(&s), through)
        .unwrap()
        .unwrap();
    let m = s.list_mailboxes("a").unwrap().unwrap().remove(0);
    assert!(!m.known());
    assert!(!plane(&s).purge_due(&m, through + Store::MAILBOX_KEPT_SECS - 1));
}

/// A row an older server wrote has neither field.
#[test]
fn a_row_without_a_restore_reads_as_none() {
    let (_d, s) = two();
    let row = serde_json::to_value(plane(&s)).unwrap();
    assert!(row.get("restore").is_none());
    let read: MailboxPlane = serde_json::from_value(row).unwrap();
    assert!(!read.in_restore());
}

/// The disk from before serves on, also if an earlier run held the row; a later restore isn't touched.
#[test]
fn one_cut_short_is_given_up() {
    let (_d, s) = held();
    let mbx = plane(&s).mbx_id;
    hold(&s, 7);
    let was = plane(&s);
    s.give_up_mail_restore("a", &mbx, 6, NOW).unwrap();
    s.give_up_mail_restore("a", "another", 7, NOW).unwrap();
    assert_eq!(plane(&s), was);
    for _ in 0..2 {
        s.give_up_mail_restore("a", &mbx, 8, NOW).unwrap();
        let p = plane(&s);
        assert!(!p.in_restore() && p.state == PlaneState::Starting);
    }
    // One that is through stays as it is.
    hold(&s, 9);
    s.mail_restore_through(&plane(&s), NOW).unwrap().unwrap();
    let was = plane(&s);
    s.give_up_mail_restore("a", &mbx, 9, NOW).unwrap();
    assert_eq!(plane(&s), was);
}
