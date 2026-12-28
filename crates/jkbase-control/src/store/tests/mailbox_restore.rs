//! The hold on a plane whose disk was put back: what opens it, what it forbids, and that whoever says
//! it again loses nothing.

use super::mailboxes::{FREE, NOW, ROOM, two};
use super::*;
use crate::store::test_support::by;

const JO: &str = "jo@a.example";
const TAKEN: u64 = NOW - 100;

fn plane(s: &Store) -> MailboxPlane {
    s.mailbox_plane("a").unwrap().unwrap()
}

fn hold(s: &Store, restored_at: u64) -> MailboxPlane {
    let mbx = plane(s).mbx_id;
    s.hold_restored_mail("a", &mbx, restored_at, TAKEN, NOW)
        .unwrap()
}

/// `a` served, and its disk was then restored.
fn held() -> (tempfile::TempDir, Store) {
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
    }
}

fn restore(s: &Store) -> Restore {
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
    s.list_cancelled_mail(&seen, &[letter("q1")]).unwrap();
    s.list_remade_mailboxes(&seen, &["mb".into(), "mb".into()])
        .unwrap();
    assert_eq!(hold(&s, 1), plane(&s));
    let r = restore(&s);
    assert_eq!((r.cancelled.len(), r.remade.len()), (1, 1));
    // The row said it was through, and the disk's mark says it isn't.
    s.mail_restore_through(&seen, NOW).unwrap().unwrap();
    let p = hold(&s, 1);
    assert!(p.in_restore() && p.state == PlaneState::Starting);
    assert_eq!(restore(&s).cancelled, r.cancelled);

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
    assert_eq!(s.list_cancelled_mail(&late, &[letter("q")]).unwrap(), None);
}

#[test]
fn what_a_guest_lists_is_bounded() {
    let (_d, s) = held();
    let many: Vec<_> = (0..Store::CANCELLED_LISTED + 5)
        .map(|n| letter(&format!("q{n}")))
        .collect();
    s.list_cancelled_mail(&plane(&s), &many).unwrap().unwrap();
    let r = restore(&s);
    assert_eq!(
        (r.cancelled.len(), r.cancelled_more),
        (Store::CANCELLED_LISTED, 5)
    );
    hold(&s, 2);
    let long = CancelledLetter {
        id: "q\n1".into(),
        to: vec!["é\u{1b}".repeat(500); 50],
    };
    s.list_cancelled_mail(&plane(&s), &[long]).unwrap().unwrap();
    let l = &restore(&s).cancelled[0];
    assert_eq!((l.id.as_str(), l.to.len()), ("q1", 10));
    assert_eq!(l.to[0], "é".repeat(100));
}

#[test]
fn an_upgrade_of_the_disk_before_is_forgotten() {
    let (_d, s) = two();
    let seen = s.record_mail_vm(&plane(&s)).unwrap().plane;
    let on = s.step_mailbox_plane(&seen, PlaneStep::On).unwrap().unwrap();
    s.begin_mail_upgrade(&on, false, NOW).unwrap();
    let p = hold(&s, 1);
    assert!(p.upgrade.is_none() && p.state == PlaneState::Starting);
    s.mail_vm_may_run("a").unwrap();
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
    let due = gone.purge_unix().unwrap();
    let purge = |now| s.purge_mailbox(&mbx, &jo.id, now).unwrap();
    assert_eq!(purge(due), MailboxPurge::NotDue);
    let through = due + 5;
    s.mail_restore_through(&plane(&s), through)
        .unwrap()
        .unwrap();
    let later = through + Store::MAILBOX_KEPT_SECS;
    assert_eq!(purge(later - 1), MailboxPurge::NotDue);
    let back = s.restore_mailbox("a", by("t1"), JO, later - 1).unwrap();
    assert_eq!(back.unwrap().undeleted, gone.deleted_unix);
    // A deletion of after counts by itself.
    let again = s.delete_mailbox("a", by("t1"), JO, later).unwrap().unwrap();
    assert_eq!(again.purge_unix(), Some(later + Store::MAILBOX_KEPT_SECS));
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
