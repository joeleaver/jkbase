//! `--mail`: what the operator is told of the mail disks that are left, and the ways out of a restore that
//! was cut short.

use super::mail::{BEFORE, Mail, NEWEST, OLD, REPLACE, VM, machine};
use super::*;
use crate::mail_vm::places;
use crate::mail_vm::restore_mark::Stands;
use jkbase_control::store::PlaneState;
use jkbase_control::store::test_support::{edit_backup_copy, edit_mailbox_plane};
use std::rc::Rc;

const GIVE_UP: [&str; 4] = ["--mail", "--project", P, "--give-up"];
const FIX: &str = "restore-disk --mail --all";

/// The machine with a mail disk that no upgrade is at.
async fn quiet() -> Mail {
    let m = machine(true).await;
    let seen = m.plane();
    let over = jkbase_control::store::UpgradeMove::Proven { now: 3 };
    m.l.control()
        .step_mail_upgrade(&seen, over)
        .unwrap()
        .unwrap();
    m.put("data-disks/shop.mail.img.proven", b"");
    m
}

impl Mail {
    /// Refused, whatever a crash left to clear up; nothing boots after it that didn't before.
    async fn no_give_up(&self) -> String {
        let (disk, plane, stands) = (self.live(), self.plane(), self.stands());
        let r = self.l.run(&GIVE_UP).await;
        assert_eq!(r.code, 1, "{}", r.out);
        assert!(self.live() == disk && self.plane() == plane && self.stands() == stands);
        r.err
    }
}

#[tokio::test]
async fn an_apps_command_names_the_mail_disks_it_left_out() {
    let m = machine(false).await;
    for args in [vec![], vec!["--all"], vec!["--all"], vec![]] {
        // First with the app's disk lost, then with only the mail disk.
        let out = m.l.done(&args).await;
        assert!(out.contains("MAIL DISKS STILL MISSING"), "{args:?}: {out}");
        assert!(out.contains(P) && out.contains(FIX), "{args:?}: {out}");
    }
    let m = machine(false).await;
    let out = m.l.done(&["--project", P, "--newest"]).await;
    assert!(out.contains(FIX), "{out}");
    let out = m.l.done(&["--mail"]).await;
    assert!(out.contains("of each with --mail --all"), "{out}");
    m.l.done(&["--mail", "--all"]).await;
    let out = m.l.done(&["--all"]).await;
    assert!(!out.contains("MAIL DISK"), "{out}");
}

#[tokio::test]
async fn one_cut_short_is_no_success() {
    let m = machine(true).await;
    super::crash::crash(&m.l, &REPLACE, Step::Held).await;
    let r = m.l.run(&["--mail", "--all"]).await;
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(
        r.err.contains("cut short") && r.err.contains(P),
        "{}",
        r.err
    );
    assert!(!r.out.contains("No project without"), "{}", r.out);
    let out = m.l.done(&["--all"]).await;
    assert!(out.contains("MAIL DISK CUT SHORT"), "{out}");
}

#[tokio::test]
async fn a_restore_cut_short_is_given_up() {
    for at in [Step::Noted, Step::Cleared, Step::Held] {
        let m = quiet().await;
        super::crash::crash(&m.l, &REPLACE, at).await;
        assert_eq!(m.stands(), Stands::CutShort, "{at:?}");
        // Cut off once more, it can still be.
        super::crash::crash(&m.l, &REPLACE, Step::Noted).await;
        m.l.done(&GIVE_UP).await;
        assert_eq!(m.stands(), Stands::No, "{at:?}");
        assert_eq!(m.live().as_deref(), Some(OLD), "{at:?}");
        m.check().unwrap();
        assert!(!m.plane().in_restore(), "{at:?}");
        let e = m.no_give_up().await;
        assert!(e.contains("none to give up"), "{e}");
    }
}

/// Else it would be a way around the steps, or boot a disk of half an upgrade.
#[tokio::test]
async fn nothing_else_is_given_up() {
    let m = quiet().await;
    m.l.done(&REPLACE).await;
    let e = m.no_give_up().await;
    assert!(e.contains("none to give up"), "in place: {e}");
    // Over a disk whose own steps are outstanding.
    super::crash::crash(&m.l, &REPLACE, Step::Held).await;
    let e = m.no_give_up().await;
    assert!(e.contains("isn't known to be fit"), "{e}");
    assert_eq!(m.stands(), Stands::CutShort);

    let m = machine(true).await;
    super::crash::crash(&m.l, &REPLACE, Step::Held).await;
    let e = m.no_give_up().await;
    assert!(e.contains("isn't known to be fit"), "half an upgrade: {e}");
    let m = machine(false).await;
    super::crash::crash(&m.l, &NEWEST, Step::Held).await;
    let e = m.no_give_up().await;
    assert!(e.contains("isn't known to be fit"), "no disk: {e}");
}

#[tokio::test]
async fn a_mark_that_cant_be_read_is_restored_over_and_stops_nobody() {
    let m = machine(true).await;
    let id = m.plane().mbx_id;
    for damaged in ["data-disks/shop.mail.mbx", "data-disks/shop.mail.restored"] {
        m.put(damaged, format!("{id}\n{{").as_bytes());
        assert!(m.check().is_err(), "{damaged}");
        let out = m.l.done(&["--mail"]).await;
        assert!(out.contains("CUT SHORT"), "{out}");
        assert_eq!(m.l.run(&["--mail", "--all"]).await.code, 1);
        assert!(m.l.run(&GIVE_UP).await.code == 1, "{damaged}");
        m.l.done(&REPLACE).await;
        assert_eq!(m.stands(), Stands::Held, "{damaged}");
    }
    assert!(m.kept().contains(&BEFORE.to_vec()) && m.kept().contains(&OLD.to_vec()));
}

#[tokio::test]
async fn off_revoked_and_failed_ones() {
    for state in [PlaneState::Off, PlaneState::Revoked, PlaneState::Failed] {
        let m = machine(false).await;
        let seen = m.plane();
        let s = m.l.control();
        match state {
            PlaneState::Off => {
                edit_mailbox_plane(&s, P, |p| p.state = PlaneState::Off);
            }
            PlaneState::Revoked => {
                s.revoke_mail(P, "", 3).unwrap();
            }
            _ => {
                let failed = jkbase_control::store::PlaneStep::Failed("lost");
                s.step_mailbox_plane(&seen, failed).unwrap();
            }
        }
        drop(s);
        let out = m.l.done(&NEWEST).await;
        let p = m.plane();
        let after = match state {
            PlaneState::Failed => PlaneState::Starting,
            s => s,
        };
        assert_eq!(p.state, after);
        assert!(p.in_restore() && m.stands() == Stands::Held, "{state:?}");
        assert!(places::check(&m.l.data(), &p).is_err(), "{state:?}");
        assert!(out.contains("outstanding"), "{out}");
        assert_eq!(out.contains("switched off"), state == PlaneState::Off);
        assert_eq!(out.contains("also revoked"), state == PlaneState::Revoked);
    }
}

#[tokio::test]
async fn no_room_a_signal_and_a_vm_that_came_meanwhile_leave_it_as_it_was() {
    let m = machine(true).await;
    FREE.set(Some(1));
    m.l.refused(&REPLACE).await;
    FREE.set(None);
    m.assert_between(true, Step::Fetched, "no room");

    // Someone took the disk while the copy was fetched.
    let came = Box::new(|s: Step| {
        if s == Step::Fetched {
            LOOPS.set(vec!["/dev/loop9".into()]);
        }
        Ok(())
    });
    let r = m.l.run_after(&REPLACE, &Interrupt::default(), came).await;
    LOOPS.set(Vec::new());
    assert!(r.code == 1 && r.err.contains("/dev/loop9"), "{}", r.err);
    m.assert_between(true, Step::Fetched, "in use");
    assert!(m.l.remembers(VM), "its memory goes only after that");

    let stop = Rc::new(Interrupt::default());
    let said = Rc::new(RefCell::new(Vec::new()));
    let (hit, to) = (stop.clone(), said.clone());
    let fetched = Box::new(move |_: Step| {
        assert_eq!(hit.hit(&mut *to.borrow_mut(), || 7), Some(7));
        anyhow::bail!("the process ended")
    });
    m.l.run_after(&REPLACE, &stop, fetched).await;
    let said = String::from_utf8(said.take()).unwrap();
    assert!(said.contains("No mail disk was placed"), "{said}");
    assert!(!m.l.staging().exists());
    m.assert_between(true, Step::Fetched, "a signal");
}

#[tokio::test]
async fn a_copy_of_several_files_is_refused() {
    let m = machine(true).await;
    edit_backup_copy(&m.l.control(), &m.item, "r/mail", |c| c.index_seq = Some(1));
    let e = m.l.refused(&REPLACE).await;
    assert!(e.contains("several files"), "{e}");
    m.assert_between(true, Step::Fetched, "several");
}

#[tokio::test]
async fn one_a_newer_server_wrote_is_left_alone() {
    let m = machine(true).await;
    edit_mailbox_plane(&m.l.control(), P, |p| p.state = PlaneState::Unknown);
    let e = m.l.refused(&REPLACE).await;
    assert!(e.contains("a newer version"), "{e}");
}
