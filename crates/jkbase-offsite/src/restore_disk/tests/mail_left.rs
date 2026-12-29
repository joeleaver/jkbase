//! `--mail`: what the operator is told of the mail disks that are left, and the ways out of a restore that
//! was cut short.

use super::mail::{BEFORE, Mail, NEWEST, OLD, REPLACE, VM, machine};
use super::*;
use jkbase_mail_disk::places;
use jkbase_mail_disk::restore_mark::Stands;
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
    assert!(
        out.contains("CUT SHORT") && out.contains("--mail --newest --replace"),
        "{out}"
    );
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

/// Killed when what an upgrade left was gone, and with it what says that its version passed its checks,
/// but the row didn't know yet: an undo would look for a copy that has another name.
#[tokio::test]
async fn given_up_over_an_upgrade_that_was_proven_but_not_recorded() {
    for at in [
        &[Step::Cleared][..],
        &[Step::Cleared, Step::Cleared],
        &[Step::Noted],
    ] {
        let m = machine(true).await;
        m.put("data-disks/shop.mail.img.proven", b"");
        assert!(m.plane().in_upgrade());
        for at in at {
            super::crash::crash(&m.l, &REPLACE, *at).await;
        }
        m.l.done(&GIVE_UP).await;
        assert_eq!(m.live().as_deref(), Some(OLD), "{at:?}");
        let layers = std::fs::read(m.at("content-images/shop.mail.ext4"));
        assert_eq!(
            layers.unwrap(),
            b"new layers",
            "{at:?}: they are of its version"
        );
        assert_eq!(m.stands(), Stands::No, "{at:?}");
        m.check().unwrap();
        // Over; or the keeper ends it, by what is still there.
        let proven = m.at("data-disks/shop.mail.img.proven").exists();
        assert_eq!(m.plane().in_upgrade(), at == [Step::Noted], "{at:?}");
        assert_eq!(proven, at == [Step::Noted], "{at:?}");
        let copies = m.kept().len() + usize::from(m.at("data-disks/shop.mail.img.old").exists());
        assert_eq!(copies, 1, "{at:?}: the disk of before the upgrade");
    }
}

/// The data directory was copied: whether the disk is the copy or the one from before, nobody can tell.
#[tokio::test]
async fn after_a_move_nothing_is_given_up() {
    for at in [Step::Held, Step::Placed] {
        let m = quiet().await;
        super::crash::crash(&m.l, &REPLACE, at).await;
        let live = m.at("data-disks/shop.mail.img");
        let copied = live.with_extension("copied");
        std::fs::copy(&live, &copied).unwrap();
        std::fs::rename(copied, &live).unwrap();
        let e = m.no_give_up().await;
        assert!(
            e.contains("data directory was copied") && e.contains("--replace"),
            "{at:?}: {e}"
        );
        let e = m.check().unwrap_err().to_string();
        assert!(e.contains("neither the copy") && e.len() < 200, "{e}");
        let out = m.l.done(&["--mail"]).await;
        assert!(!out.contains("--give-up"), "{out}");
        // The way out.
        m.l.done(&REPLACE).await;
        assert_eq!(m.stands(), Stands::Held, "{at:?}");
    }
}

/// Only the record of the last restore, which was through: the disk itself is as good as any.
/// Moved away in a hold, all steps would be done again, on a disk that may have served since.
#[tokio::test]
async fn a_record_damaged_in_a_hold_has_another_way_out() {
    let m = quiet().await;
    let id = m.plane().mbx_id;
    m.l.control().hold_restored_mail(P, &id, 7, 5, 6).unwrap();
    m.put("data-disks/shop.mail.restored", b"{");
    let out = m.l.done(&["--mail"]).await;
    assert!(out.contains("don't move the record away"), "{out}");
    assert!(!out.contains("nothing is wrong with it"), "{out}");
    let r = m.l.run(&GIVE_UP).await;
    assert!(
        r.code == 1 && r.err.contains("don't move the record"),
        "{}",
        r.err
    );
    // The way it names.
    m.l.done(&REPLACE).await;
    assert_ne!(m.live().as_deref(), Some(OLD));
    assert_eq!(m.stands(), Stands::Held);
    assert!(m.plane().in_restore());
}

#[tokio::test]
async fn a_disk_that_nobody_can_say_whose_it_is_is_named_with_the_way_out() {
    for marker in [&b"{"[..], b"", b"mbx-0123456789abcdef0123456789abcdef"] {
        let m = quiet().await;
        m.put("data-disks/shop.mail.mbx", marker);
        let out = m.l.done(&["--mail"]).await;
        assert!(out.contains("shop.mail.mbx is DAMAGED, missing"), "{out}");
        assert!(
            out.contains("move ") && out.contains("shop.mail.* away"),
            "{out}"
        );
        let r = m.l.run(&["--mail", "--all"]).await;
        assert_eq!(r.code, 1, "{}", r.out);
        assert_eq!(m.live().as_deref(), Some(OLD), "it is left as it is");
        // The way it names.
        let away = m.at("away");
        std::fs::create_dir(&away).unwrap();
        for f in std::fs::read_dir(m.at("data-disks")).unwrap() {
            let f = f.unwrap();
            if f.file_name().to_string_lossy().starts_with("shop.mail.") {
                std::fs::rename(f.path(), away.join(f.file_name())).unwrap();
            }
        }
        m.l.done(&NEWEST).await;
        assert!(m.live().is_some_and(|d| d != OLD));
        assert_eq!(std::fs::read(away.join("shop.mail.img")).unwrap(), OLD);
        assert_eq!(m.stands(), Stands::Held);
        assert!(m.plane().in_restore());
    }
}

#[tokio::test]
async fn a_damaged_record_is_named_with_the_way_out() {
    let m = quiet().await;
    let record = m.at("data-disks/shop.mail.restored");
    std::fs::write(&record, "{").unwrap();
    let out = m.l.done(&["--mail"]).await;
    let way = format!("move {} away", record.display());
    assert!(out.contains("DAMAGED") && out.contains(&way), "{out}");
    let r = m.l.run(&["--mail", "--all"]).await;
    assert!(
        r.code == 1 && r.err.contains("a file beside them is damaged"),
        "{}",
        r.err
    );
    let r = m.l.run(&GIVE_UP).await;
    assert!(r.code == 1 && r.err.contains(&way), "{}", r.err);
    assert_eq!(m.live().as_deref(), Some(OLD));
    m.l.done(&["--mail", "--project", P]).await;
    std::fs::remove_file(&record).unwrap();
    assert_eq!(m.stands(), Stands::No);
    m.check().unwrap();
}

#[tokio::test]
async fn without_birth_times_nothing_is_begun() {
    let m = machine(true).await;
    NO_BIRTHS.set(true);
    // Said before hours of fetching.
    m.l.s3.state().refuse_gets = true;
    let fetched = Box::new(|s| panic!("came to {s:?}"));
    let r =
        m.l.run_after(&REPLACE, &Interrupt::default(), fetched)
            .await;
    NO_BIRTHS.set(false);
    assert!(
        r.code == 1 && r.err.contains("keeps no birth times"),
        "{}",
        r.err
    );
    m.assert_between(true, Step::Fetched, "no births");
    assert!(m.l.remembers(VM) && !m.l.staging().exists());
}

/// The disks kept are the platform's doing, and take the project's room.
#[tokio::test]
async fn who_is_over_the_quota_for_them_is_told() {
    let m = quiet().await;
    let limits = |bytes| {
        let s = m.l.control();
        let mut q = s.get_quota(P).unwrap();
        q.storage_bytes_max = bytes;
        s.set_quota(P, &q).unwrap();
    };
    limits(u64::MAX);
    let out = m.l.done(&REPLACE).await;
    assert!(
        out.contains("none can be given up before the restore is through"),
        "{out}"
    );
    assert!(!out.contains("OVER ITS STORAGE QUOTA"), "{out}");
    limits(1);
    for args in [&["--mail", "--project", P][..], &REPLACE] {
        let out = m.l.done(args).await;
        assert!(
            out.contains("PROJECT shop IS OVER ITS STORAGE QUOTA"),
            "{out}"
        );
    }
}

#[tokio::test]
async fn a_mark_that_cant_be_read_is_restored_over_and_stops_nobody() {
    let m = machine(true).await;
    let id = m.plane().mbx_id;
    for damaged in ["data-disks/shop.mail.mbx", "data-disks/shop.mail.restored"] {
        m.put(damaged, format!("{id}\n{{").as_bytes());
        assert!(m.check().is_err(), "{damaged}");
        let out = m.l.done(&["--mail"]).await;
        assert!(out.contains("DAMAGED") && !out.contains("move "), "{out}");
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
