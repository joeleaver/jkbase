//! An upgrade's record: which step follows which, what may run and serve at each, and what a
//! revocation, a deletion or a late driver finds.

use super::mailboxes::{NOW, ROOM, two};
use super::*;
use UpgradeMove::{Back, Copy, IsBack, Proven, Refused, Try};

const TRY: UpgradeMove = Try { copy_ino: 7 };
const DONE: UpgradeMove = Proven { now: NOW };

fn plane(s: &Store, project: &str) -> MailboxPlane {
    s.mailbox_plane(project).unwrap().unwrap()
}

/// `project`'s mail server serves.
fn on(s: &Store, project: &str) {
    let seen = s.record_mail_vm(&plane(s, project)).unwrap().plane;
    s.step_mailbox_plane(&seen, PlaneStep::On).unwrap().unwrap();
}

fn begin(s: &Store, project: &str) -> UpgradeBegin {
    s.begin_mail_upgrade(&plane(s, project), false, NOW)
        .unwrap()
}

fn go(s: &Store, to: UpgradeMove) -> Result<MailboxPlane> {
    Ok(s.step_mail_upgrade(&plane(s, "a"), to)?.expect("as seen"))
}

/// `a` serves, and its upgrade has taken `steps`.
fn at(steps: &[UpgradeMove]) -> (tempfile::TempDir, Store) {
    let (d, s) = two();
    on(&s, "a");
    assert!(matches!(begin(&s, "a"), UpgradeBegin::Begun(_)));
    for to in steps {
        go(&s, *to).unwrap();
    }
    (d, s)
}

fn step(s: &Store) -> UpgradeStep {
    plane(s, "a").upgrade.unwrap().step
}

fn may(s: &Store) -> bool {
    s.mail_vm_may_run("a").is_ok()
}

fn secret(s: &Store) -> String {
    let p = plane(s, "a");
    let secret = s.mail_management_secret("a", &p.mbx_id).unwrap();
    secret.expose().to_string()
}

/// Every place an unfinished upgrade can be killed at, and whether its VM may run there.
const UNFINISHED: [(&[UpgradeMove], bool); 6] = [
    (&[], true),
    (&[Copy], false),
    (&[Copy, TRY], true),
    (&[Back("x")], false),
    (&[Copy, Back("x")], false),
    (&[Copy, TRY, Back("x")], false),
];

#[test]
fn a_good_upgrade_opens_only_at_its_end() {
    let (_d, s) = two();
    on(&s, "a");
    let old = secret(&s);
    let UpgradeBegin::Begun(p) = begin(&s, "a") else {
        panic!("not begun")
    };
    assert_eq!(
        (p.state, step(&s)),
        (PlaneState::Upgrading, UpgradeStep::Asked)
    );
    assert_eq!(s.mailbox_changes("a", 1).unwrap()[0].what, "upgrade");
    go(&s, Copy).unwrap();
    assert_eq!(secret(&s), old);
    let trying = go(&s, TRY).unwrap();
    assert_eq!(trying.state, PlaneState::Upgrading);
    assert_eq!(trying.upgrade.unwrap().copy_ino, Some(7));
    let new = secret(&s);
    assert_ne!(new, old, "a new one with the new version");
    let done = go(&s, DONE).unwrap();
    assert!(done.state == PlaneState::On && !done.in_upgrade() && may(&s));
    let kept = done.upgrade.unwrap();
    assert_eq!(kept.step, UpgradeStep::Kept);
    assert_eq!(kept.kept_until_unix, Some(NOW + UPGRADE_COPY_KEPT_SECS));
    assert_eq!(secret(&s), new);
    // From here only forward.
    assert!(go(&s, Back("late")).is_err() && go(&s, IsBack).is_err());
}

/// Down for a larger disk, days after: an undo would put a disk without the mail since in its place.
#[test]
fn an_upgrade_that_is_over_is_never_undone() {
    for steps in [&[Copy, TRY, DONE][..], &[Copy, TRY, Back("x"), IsBack]] {
        let (_d, s) = at(steps);
        let seen = plane(&s, "a");
        if seen.state == PlaneState::On {
            s.step_mailbox_plane(&seen, PlaneStep::Starting).unwrap();
        }
        let before = plane(&s, "a");
        assert_eq!(before.state, PlaneState::Starting);
        for to in [Copy, TRY, DONE, Back("x"), IsBack] {
            assert!(go(&s, to).is_err(), "{steps:?}, {to:?}");
        }
        assert_eq!(plane(&s, "a"), before);
    }
}

/// The old version serves on, as it did; but never from a step that may have changed its disk, nor
/// if it was revoked and enabled again meanwhile.
#[test]
fn only_one_that_changed_nothing_can_be_refused() {
    for (steps, _) in UNFINISHED {
        let (_d, s) = at(steps);
        let (old, before) = (secret(&s), plane(&s, "a"));
        let refused = go(&s, Refused("no room"));
        if !steps.is_empty() {
            assert!(refused.is_err(), "{steps:?}");
            assert_eq!(plane(&s, "a"), before);
            continue;
        }
        let on = refused.unwrap();
        assert!(on.state == PlaneState::On && !on.in_upgrade() && may(&s));
        let record = on.upgrade.unwrap();
        assert_eq!(record.step, UpgradeStep::WentBack);
        assert_eq!(record.why.as_deref(), Some("no room"));
        assert!(record.refused);
        assert_eq!(secret(&s), old);
        // Whoever drove it knows the plane of before.
        assert!(s.step_mail_upgrade(&before, Copy).unwrap().is_none());
        assert!(matches!(begin(&s, "a"), UpgradeBegin::Begun(_)));
    }
    let (_d, s) = at(&[]);
    s.revoke_mail("a", "", NOW).unwrap();
    assert!(go(&s, Refused("no room")).is_err(), "it stays revoked");
}

#[test]
fn wherever_it_is_killed_it_can_only_be_undone_and_never_serves_unproven() {
    for (steps, runs) in UNFINISHED {
        let (_d, s) = at(steps);
        let p = plane(&s, "a");
        assert!(
            p.in_upgrade() && p.state == PlaneState::Upgrading,
            "{steps:?}"
        );
        assert_eq!(may(&s), runs, "{steps:?}");
        for past in [PlaneStep::On, PlaneStep::Starting] {
            assert!(s.step_mailbox_plane(&p, past).is_err(), "{steps:?}");
        }
        if step(&s) != UpgradeStep::Trying {
            assert!(go(&s, DONE).is_err(), "{steps:?}");
        }
        if step(&s) != UpgradeStep::Back {
            assert!(go(&s, IsBack).is_err(), "{steps:?}");
            go(&s, Back("no\r\nanswer")).unwrap();
        }
        assert!(!may(&s), "{steps:?}");
        let back = go(&s, IsBack).unwrap();
        assert_eq!(back.state, PlaneState::Starting, "{steps:?}");
        let record = back.upgrade.clone().unwrap();
        assert_eq!(
            (record.step, record.copy_ino),
            (UpgradeStep::WentBack, None)
        );
        assert!(record.why.is_some_and(|w| !w.contains('\n')));
        assert!(may(&s));
        s.step_mailbox_plane(&back, PlaneStep::On).unwrap().unwrap();
        assert!(
            matches!(begin(&s, "a"), UpgradeBegin::Begun(_)),
            "once more"
        );
    }
}

#[test]
fn no_step_is_left_out_or_taken_twice() {
    let after = [
        (&[][..], [true, false, false]),
        (&[Copy][..], [false, true, false]),
        (&[Copy, TRY][..], [false, false, true]),
        (&[Copy, TRY, Back("x")][..], [false; 3]),
        (&[Copy, TRY, DONE][..], [false; 3]),
    ];
    for (steps, may) in after {
        for (to, may) in [Copy, TRY, DONE].into_iter().zip(may) {
            let (_d, s) = at(steps);
            let before = plane(&s, "a");
            assert_eq!(go(&s, to).is_ok(), may, "{steps:?}, {to:?}");
            assert_eq!(plane(&s, "a") == before, !may, "{steps:?}, {to:?}");
        }
    }
}

/// Revoked in the middle and enabled again: the disk may be the unproven version's.
#[test]
fn a_revoked_upgrade_has_to_be_undone_before_anything_starts() {
    for (steps, _) in UNFINISHED {
        let (_d, s) = at(steps);
        let driver = plane(&s, "a");
        s.revoke_mail("a", "", NOW).unwrap();
        for to in [Copy, TRY, DONE, Back("x"), IsBack] {
            assert_eq!(s.step_mail_upgrade(&driver, to).unwrap(), None);
        }
        for to in [Copy, TRY, DONE] {
            assert!(go(&s, to).is_err(), "{steps:?}, {to:?}");
        }
        s.approve_mail("a", "", NOW).unwrap();
        let on = s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap();
        assert!(matches!(on, PlaneEnable::Enabled(_)));
        assert!(!may(&s), "{steps:?}");
        let started = plane(&s, "a");
        assert!(s.step_mailbox_plane(&started, PlaneStep::On).is_err());
        assert!(s.record_mail_vm(&started).is_err());
        if step(&s) != UpgradeStep::Back {
            go(&s, Back("revoked")).unwrap();
        }
        assert_eq!(go(&s, IsBack).unwrap().state, PlaneState::Starting);
        assert!(may(&s), "{steps:?}");
    }
}

#[test]
fn undoing_starts_nothing_that_was_stopped_meanwhile() {
    let (_d, s) = at(&[Copy, TRY]);
    s.revoke_mail("a", "", NOW).unwrap();
    go(&s, Back("revoked")).unwrap();
    assert_eq!(go(&s, IsBack).unwrap().state, PlaneState::Revoked);

    let (_d, s) = at(&[Copy, TRY]);
    let seen = plane(&s, "a");
    s.step_mailbox_plane(&seen, PlaneStep::Failed("no disk"))
        .unwrap();
    assert!(!may(&s));
    go(&s, Back("failed")).unwrap();
    let back = go(&s, IsBack).unwrap();
    assert_eq!(back.state, PlaneState::Failed);
    assert_eq!(back.failure.as_deref(), Some("no disk"));
}

#[test]
fn a_deleted_plane_takes_its_upgrade_along() {
    for (steps, _) in UNFINISHED {
        let (_d, s) = at(steps);
        let driver = plane(&s, "a");
        s.delete_mailbox_plane("a", NOW).unwrap();
        s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap();
        for to in [Copy, TRY, DONE, Back("x"), IsBack] {
            assert_eq!(s.step_mail_upgrade(&driver, to).unwrap(), None);
        }
        assert_eq!(plane(&s, "a").upgrade, None);
        let left = s.mail_vms_to_remove().unwrap();
        assert!(left.iter().any(|l| l.mbx_id == driver.mbx_id));
    }
}

#[test]
fn one_at_a_time_and_only_one_that_serves() {
    let (_d, s) = two();
    assert_eq!(begin(&s, "a"), UpgradeBegin::NotOn(PlaneState::Starting));
    on(&s, "a");
    on(&s, "b");
    assert!(matches!(begin(&s, "a"), UpgradeBegin::Begun(_)));
    assert_eq!(begin(&s, "a"), UpgradeBegin::Busy("a".into()));
    assert_eq!(begin(&s, "b"), UpgradeBegin::Busy("a".into()));
    assert_eq!(plane(&s, "b").state, PlaneState::On);
    for to in [Copy, TRY, DONE] {
        go(&s, to).unwrap();
    }
    assert!(matches!(begin(&s, "b"), UpgradeBegin::Begun(_)));
    // Failed or revoked in the middle, it still has to be put back.
    let failed = PlaneStep::Failed("x");
    s.step_mailbox_plane(&plane(&s, "b"), failed).unwrap();
    let again = || s.begin_mail_upgrade(&plane(&s, "a"), true, NOW).unwrap();
    assert_eq!(again(), UpgradeBegin::Busy("b".into()));
    s.revoke_mail("b", "", NOW).unwrap();
    assert_eq!(again(), UpgradeBegin::Busy("b".into()));
    for to in [Back("x"), IsBack] {
        s.step_mail_upgrade(&plane(&s, "b"), to).unwrap().unwrap();
    }
    assert!(matches!(again(), UpgradeBegin::Begun(_)));
    for to in [Copy, TRY, DONE] {
        go(&s, to).unwrap();
    }
    // A row nobody can read may be of one that is at it.
    let a = plane(&s, "a");
    let txn = s.db.begin_write().unwrap();
    let mut t = txn.open_table(MAILBOX_PLANE).unwrap();
    t.insert("b", b"{".as_slice()).unwrap();
    drop(t);
    txn.commit().unwrap();
    assert!(s.begin_mail_upgrade(&a, true, NOW).is_err());
}

/// Whoever decided on what it saw decides anew: the copy it gives up may be another upgrade's by now.
#[test]
fn one_that_changed_since_it_was_seen_isnt_begun() {
    let (_d, s) = two();
    on(&s, "a");
    let seen = plane(&s, "a");
    assert!(matches!(begin(&s, "a"), UpgradeBegin::Begun(_)));
    for to in [Copy, TRY, DONE] {
        go(&s, to).unwrap();
    }
    let kept = plane(&s, "a");
    let late = s.begin_mail_upgrade(&seen, true, NOW + 9).unwrap();
    assert_eq!(late, UpgradeBegin::Changed);
    assert_eq!(plane(&s, "a"), kept);
    s.delete_mailbox_plane("a", NOW).unwrap();
    let gone = s.begin_mail_upgrade(&kept, true, NOW).unwrap();
    assert_eq!(gone, UpgradeBegin::Changed);
}

/// By its time of beginning an upgrade is told from the one before, also within a second or with
/// the clock set back; and one put back from one that changed nothing.
#[test]
fn an_upgrade_isnt_taken_for_the_one_before() {
    let (_d, s) = at(&[]);
    let begun = |s: &Store| plane(s, "a").upgrade.unwrap().begun_unix;
    go(&s, Refused("x")).unwrap();
    for now in [NOW, NOW - 5] {
        let last = begun(&s);
        s.begin_mail_upgrade(&plane(&s, "a"), false, now).unwrap();
        assert_eq!(begun(&s), last + 1);
        assert!(!plane(&s, "a").upgrade.unwrap().refused);
        go(&s, Refused("x")).unwrap();
    }
    s.begin_mail_upgrade(&plane(&s, "a"), false, NOW).unwrap();
    go(&s, Back("x")).unwrap();
    go(&s, IsBack).unwrap();
    assert!(!plane(&s, "a").upgrade.unwrap().refused);
}

#[test]
fn a_kept_copy_goes_only_when_it_is_given_up_or_deleted() {
    let (_d, s) = at(&[Copy, TRY]);
    assert!(!s.mail_upgrade_copy_gone(&plane(&s, "a")).unwrap());
    assert!(plane(&s, "a").in_upgrade(), "a way back is never forgotten");
    go(&s, DONE).unwrap();
    let kept = plane(&s, "a");
    let until = NOW + UPGRADE_COPY_KEPT_SECS;
    assert_eq!(begin(&s, "a"), UpgradeBegin::CopyKept(until));
    assert_eq!(plane(&s, "a"), kept);
    assert!(s.mail_upgrade_copy_gone(&kept).unwrap());
    assert_eq!(plane(&s, "a").upgrade, None);
    assert_eq!(plane(&s, "a").state_seq, kept.state_seq);
    assert!(!s.mail_upgrade_copy_gone(&kept).unwrap());

    let (_d, s) = at(&[Copy, TRY, DONE]);
    let begun = s
        .begin_mail_upgrade(&plane(&s, "a"), true, NOW + 1)
        .unwrap();
    assert!(matches!(begun, UpgradeBegin::Begun(_)));
    let record = plane(&s, "a").upgrade.unwrap();
    assert_eq!(
        (record.step, record.begun_unix),
        (UpgradeStep::Asked, NOW + 1)
    );
    assert_eq!((record.copy_ino, record.kept_until_unix), (None, None));
}

#[test]
fn a_step_of_a_newer_build_runs_nothing_and_is_kept() {
    let (_d, s) = at(&[Copy, TRY]);
    let b = plane(&s, "b");
    let mut row = serde_json::to_value(plane(&s, "a")).unwrap();
    row["upgrade"]["step"] = "moving".into();
    let row = row.to_string();
    let txn = s.db.begin_write().unwrap();
    let mut t = txn.open_table(MAILBOX_PLANE).unwrap();
    t.insert("a", row.as_bytes()).unwrap();
    drop(t);
    txn.commit().unwrap();
    assert!(!may(&s) && s.begin_mail_upgrade(&b, false, NOW).is_err());
    s.revoke_mail("a", "", NOW).unwrap();
    let t =
        s.db.begin_read()
            .unwrap()
            .open_table(MAILBOX_PLANE)
            .unwrap();
    assert_eq!(t.get("a").unwrap().unwrap().value(), row.as_bytes());
}
