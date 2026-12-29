//! `--mail`: a mail disk's copy in its place, marked and held, or nothing that boots.

use super::super::mail::remove_kept;
use super::*;
use crate::mail_vm::places;
use crate::mail_vm::restore_mark::{Stands, say_through, stands, unmark};
use anyhow::bail;
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_control::store::test_support::edit_backup_item;
use jkbase_control::store::{MailboxPlane, PlaneState, PlaneStep, UpgradeMove, mail_disk_what};

pub(super) const VM: &str = "shop.mail";
pub(super) const OLD: &[u8] = b"the one in use";
pub(super) const BEFORE: &[u8] = b"from before the upgrade";
pub(super) const NEWEST: [&str; 4] = ["--mail", "--project", P, "--newest"];
pub(super) const REPLACE: [&str; 6] = ["--mail", "--project", P, "--newest", "--replace", "--yes"];
const STEPS: [Step; 8] = [
    Step::Fetched,
    Step::Forgot,
    Step::Owned,
    Step::Kept,
    Step::Noted,
    Step::Cleared,
    Step::Held,
    Step::Placed,
];

pub(super) struct Mail {
    pub(super) l: New,
    pub(super) item: ItemId,
    /// What is on the copy.
    image: Vec<u8>,
}

/// The machine lost its mail disk, or has one that is in the middle of an upgrade; its VM slept.
pub(super) async fn machine(here: bool) -> Mail {
    machine_of(old().await, here).await
}

pub(super) async fn machine_of(o: Old, here: bool) -> Mail {
    let (copy, image) = o.copy(P, 1).await;
    let s = &o.r.store;
    s.approve_mail(P, "", 1).unwrap();
    let share = u64::from(MAIL_VM_SHARE_MIB);
    s.enable_mailboxes(P, "tenant", share, 1).unwrap();
    let plane = s.mailbox_plane(P).unwrap().unwrap();
    let plane = s.record_mail_vm(&plane).unwrap().plane;
    s.step_mailbox_plane(&plane, PlaneStep::On).unwrap();
    let item = s.mail_disk_item(P, &plane.mbx_id).unwrap().unwrap();
    let record = SentObject {
        name: "r/mail".into(),
        version_id: "1".into(),
    };
    let main = copy.main.clone().unwrap();
    s.record_mail_disk_copy(&item, record, copy.taken_unix, main)
        .unwrap();
    let m = Mail {
        l: o.lose(),
        item,
        image,
    };
    m.l.sleep(VM);
    crate::layer_plan::mail_layer_store(
        &m.l.data().join("baselayers"),
        b"base",
        Some(b"mail"),
        true,
    );
    if here {
        m.put("data-disks/shop.mail.mbx", plane.mbx_id.as_bytes());
        m.put("data-disks/shop.mail.img", OLD);
        m.put("content-images/shop.mail.ext4", b"new layers");
        m.half_upgrade();
    }
    m
}

impl Mail {
    pub(super) fn at(&self, name: &str) -> PathBuf {
        self.l.data().join("mail").join(name)
    }

    pub(super) fn put(&self, name: &str, what: &[u8]) {
        let at = self.at(name);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, what).unwrap();
    }

    pub(super) fn plane(&self) -> MailboxPlane {
        self.l.control().mailbox_plane(P).unwrap().unwrap()
    }

    pub(super) fn half_upgrade(&self) {
        self.put("data-disks/shop.mail.img.old", BEFORE);
        self.put("content-images/shop.mail.ext4.old", b"old layers");
        let s = self.l.control();
        let on = s.mailbox_plane(P).unwrap().unwrap();
        s.begin_mail_upgrade(&on, false, 2).unwrap();
        for to in [UpgradeMove::Copy, UpgradeMove::Try { copy_ino: 7 }] {
            let seen = s.mailbox_plane(P).unwrap().unwrap();
            s.step_mail_upgrade(&seen, to).unwrap().unwrap();
        }
    }

    pub(super) fn stands(&self) -> Stands {
        stands(&self.l.data(), &self.plane()).unwrap()
    }

    pub(super) fn check(&self) -> anyhow::Result<()> {
        places::check(&self.l.data(), &self.plane())
    }

    pub(super) fn live(&self) -> Option<Vec<u8>> {
        std::fs::read(self.at("data-disks/shop.mail.img")).ok()
    }

    /// Every disk that is kept, by what is on it.
    pub(super) fn kept(&self) -> Vec<Vec<u8>> {
        let own = self.l.data().join("disk-restore").join(P);
        let kept = super::super::mail::kept(&own, None).unwrap();
        let mut kept: Vec<_> = kept.iter().map(|k| std::fs::read(k).unwrap()).collect();
        kept.sort();
        kept
    }

    /// The copy is there and held, and nothing is lost of what was there.
    pub(super) fn assert_placed(&self, here: bool, what: &str) {
        assert!(self.live().as_ref() == Some(&self.image), "{what}");
        assert_eq!(self.stands(), Stands::Held, "{what}");
        let e = self.check().unwrap_err().to_string();
        assert!(
            e.contains("steps after that are outstanding"),
            "{what}: {e}"
        );
        let plane = self.plane();
        assert_eq!(plane.state, PlaneState::Starting, "{what}");
        assert!(plane.in_restore() && plane.upgrade.is_none(), "{what}");
        assert!(!self.l.remembers(VM), "{what}");
        assert!(!self.l.staging().exists(), "{what}");
        for gone in ["old", "old.part", "proven"] {
            let gone = self.at(&format!("data-disks/shop.mail.img.{gone}"));
            assert!(!gone.exists(), "{what}: {}", gone.display());
        }
        assert!(!self.at("content-images/shop.mail.ext4.old").exists());
        if here {
            assert_eq!(self.kept(), [BEFORE, OLD], "{what}");
            let layers = std::fs::read(self.at("content-images/shop.mail.ext4"));
            assert_eq!(layers.unwrap(), b"old layers", "{what}");
        } else {
            assert!(self.kept().is_empty(), "{what}");
        }
    }

    /// Between two steps: the disk as it was, or nothing that boots.
    pub(super) fn assert_between(&self, here: bool, at: Step, what: &str) {
        if at == Step::Placed {
            assert_eq!(self.stands(), Stands::Held, "{what}");
            return;
        }
        assert_eq!(self.live(), here.then(|| OLD.to_vec()), "{what}");
        if matches!(at, Step::Noted | Step::Cleared | Step::Held) {
            assert_eq!(self.stands(), Stands::CutShort, "{what}");
            let e = self.check().unwrap_err().to_string();
            assert!(e.contains("cut short"), "{what}: {e}");
            return;
        }
        assert_eq!(self.stands(), Stands::No, "{what}");
        assert_eq!(self.check().is_ok(), here, "{what}");
        let plane = self.plane();
        assert_eq!(plane.in_upgrade(), here, "{what}");
        assert!(plane.restore.is_none(), "{what}");
        if here {
            let old = self.at("data-disks/shop.mail.img.old");
            assert_eq!(std::fs::read(old).unwrap(), BEFORE, "{what}");
            let old = self.at("content-images/shop.mail.ext4.old");
            assert_eq!(std::fs::read(old).unwrap(), b"old layers", "{what}");
        }
    }
}

fn args(here: bool) -> &'static [&'static str] {
    if here { &REPLACE } else { &NEWEST }
}

#[tokio::test]
async fn a_lost_one_and_one_that_is_replaced() {
    for here in [false, true] {
        let m = machine(here).await;
        let out = m.l.done(args(here)).await;
        assert!(out.contains("on hold"), "{out}");
        m.assert_placed(here, "done");
        // The app's is another matter.
        assert!(!m.l.disk(P).exists());
        assert!(m.l.mark(P).is_none());
    }
}

#[tokio::test]
async fn after_a_crash() {
    for here in [false, true] {
        for at in STEPS {
            let m = machine(here).await;
            super::crash::crash(&m.l, args(here), at).await;
            let what = format!("{here} {at:?}");
            m.assert_between(here, at, &what);
            let again = if at == Step::Placed {
                &NEWEST
            } else {
                args(here)
            };
            m.l.done(again).await;
            m.assert_placed(here, &what);
        }
    }
}

#[tokio::test]
async fn after_an_error() {
    for here in [false, true] {
        for at in STEPS {
            let m = machine(here).await;
            let fails = Box::new(move |s| {
                if s == at {
                    bail!("failed");
                }
                Ok(())
            });
            let r =
                m.l.run_after(args(here), &Interrupt::default(), fails)
                    .await;
            let what = format!("{here} {at:?}: {}", r.err);
            assert_eq!(r.code, 1, "{what}");
            m.assert_between(here, at, &what);
            let short = matches!(at, Step::Noted | Step::Cleared | Step::Held);
            assert_eq!(r.err.contains("doesn't start"), short, "{what}");
            if !short && at != Step::Placed {
                assert!(m.kept().is_empty(), "{what}");
            }
            m.l.done(if at == Step::Placed {
                &NEWEST
            } else {
                args(here)
            })
            .await;
            m.assert_placed(here, &what);
        }
    }
}

#[tokio::test]
async fn what_a_finished_upgrade_left_doesnt_bring_the_old_layers_back() {
    let m = machine(true).await;
    m.put("data-disks/shop.mail.img.proven", b"");
    m.l.done(&REPLACE).await;
    let layers = std::fs::read(m.at("content-images/shop.mail.ext4")).unwrap();
    assert_eq!(layers, b"new layers");
    assert_eq!(m.kept(), [BEFORE, OLD]);
}

#[tokio::test]
async fn the_same_copy_again() {
    let m = machine(false).await;
    m.l.done(&NEWEST).await;
    let first = m.plane();
    let out = m.l.done(&NEWEST).await;
    assert!(out.contains("already its disk"), "{out}");
    assert_eq!(m.plane(), first);

    // The end of its hold.
    let (data, at) = (m.l.data(), first.restore.unwrap().restored_at);
    let s = m.l.control();
    say_through(&data, &m_plane(&s), 9).unwrap();
    let on = s.mail_restore_through(&m_plane(&s), 9).unwrap().unwrap();
    unmark(&data, &on, 9).unwrap();
    drop(s);
    // It is through, and stays so.
    m.l.done(&NEWEST).await;
    assert_eq!(m.plane(), on);

    // The clock was ahead at the last one, and the store is from before it.
    let ahead = at + (1 << 50);
    let said = m.at("data-disks/shop.mail.restored");
    let was = std::fs::read_to_string(&said).unwrap();
    std::fs::write(&said, was.replace(&at.to_string(), &ahead.to_string())).unwrap();
    m.l.done(&REPLACE).await;
    let on_hold = m.plane();
    assert!(on_hold.in_restore() && on_hold.upgrade.is_none());
    assert_eq!(on_hold.restore.unwrap().restored_at, ahead + 1);
    assert_eq!(m.stands(), Stands::Held);
    assert_eq!(m.kept().len(), 1);
    remove_kept(&data, P, "mbx-another").unwrap();
    assert_eq!(m.kept().len(), 1);
    remove_kept(&data, P, &on.mbx_id).unwrap();
    assert!(m.kept().is_empty(), "deleted with its plane");
}

fn m_plane(s: &Store) -> MailboxPlane {
    s.mailbox_plane(P).unwrap().unwrap()
}

#[tokio::test]
async fn refused() {
    let m = machine(true).await;
    let e = m.l.refused(&NEWEST).await;
    assert!(e.contains("add --replace"), "{e}");
    LOOPS.set(vec!["/dev/loop7".into()]);
    let e = m.l.refused(&REPLACE).await;
    LOOPS.set(Vec::new());
    assert!(e.contains("in use (/dev/loop7)"), "{e}");
    let asked = ASKED.with_borrow(|a| a.last().cloned());
    assert_eq!(asked, Some(m.at("data-disks/shop.mail.img")));

    // The newest layer isn't one it may run, and its image names none.
    let layers = m.l.data().join("baselayers");
    let blobs: Vec<_> = std::fs::read_dir(&layers).unwrap().flatten().collect();
    for blob in blobs {
        let record = blob.path().with_extension("source.json");
        let published = r#"{"version": "1.3.1", "commit": "", "published": true}"#;
        std::fs::write(record, published).unwrap();
    }
    let e = m.l.refused(&REPLACE).await;
    assert!(e.contains("the disk that is here stays"), "{e}");
    crate::layer_plan::mail_layer_store(&layers, b"base", Some(b"another"), true);

    let marker = m.at("data-disks/shop.mail.mbx");
    let id = std::fs::read(&marker).unwrap();
    std::fs::write(&marker, "mbx-another").unwrap();
    let e = m.l.refused(&REPLACE).await;
    assert!(e.contains("other mailboxes (mbx-another)"), "{e}");
    std::fs::remove_file(&marker).unwrap();
    let e = m.l.refused(&REPLACE).await;
    assert!(e.contains("doesn't say whose mail"), "{e}");
    std::fs::write(&marker, id).unwrap();

    // The app's command never takes a mail disk's copy, nor this one an app's.
    let by = |mail: bool, record: &str| {
        let mut args = vec!["--project", P, "--replace", "--yes", "--record"];
        args.extend(mail.then_some("--mail"));
        let mut args: Vec<String> = args.into_iter().map(String::from).collect();
        let at = args.iter().position(|a| a == "--record").unwrap();
        args.insert(at + 1, record.into());
        args
    };
    let app = m.l.copies(P)[0].record.name.clone();
    for (mail, record) in [(false, "r/mail"), (true, app.as_str())] {
        let args = by(mail, record);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let e = m.l.refused(&args).await;
        assert!(e.contains("the catalogue has no"), "{e}");
    }
}

/// Of the project's mailboxes before those it has, or of a deleted project of its name.
#[tokio::test]
async fn a_copy_of_other_mailboxes_goes_to_nobody() {
    type Edit = fn(&mut jkbase_control::store::BackupItem);
    let cases: [(Edit, &str); 2] = [
        (
            |i| i.what = mail_disk_what("mbx-another"),
            "mailboxes that were deleted",
        ),
        (
            |i| i.project_generation = "another".into(),
            "deleted project",
        ),
    ];
    for (edit, says) in cases {
        let m = machine(true).await;
        edit_backup_item(&m.l.control(), &m.item, edit);
        let by = ["--mail", "--project", P, "--record", "r/mail"];
        let by: Vec<&str> = by.into_iter().chain(["--replace", "--yes"]).collect();
        let e = m.l.refused(&by).await;
        assert!(e.contains(says), "{e}");
        assert!(m.l.run(&REPLACE).await.code == 1);
        m.assert_between(true, Step::Fetched, says);
    }
}

#[tokio::test]
async fn all_of_them_and_the_lists() {
    let m = machine(false).await;
    let out = m.l.done(&["--mail"]).await;
    assert!(out.contains("Project shop: LOST its mail disk"), "{out}");
    assert!(!out.contains(OTHER), "it has no mailboxes: {out}");
    let out = m.l.done(&["--mail", "--project", P]).await;
    assert!(
        out.contains("r/mail") && out.contains("no mail disk here"),
        "{out}"
    );
    super::crash::crash(&m.l, &NEWEST, Step::Held).await;
    m.l.done(&["--mail", "--all"]).await;
    m.assert_placed(false, "all");
    let out = m.l.done(&["--mail", "--all"]).await;
    assert!(out.contains("its mail disk is back already"), "{out}");

    let m = machine(true).await;
    super::crash::crash(&m.l, &REPLACE, Step::Held).await;
    let out = m.l.done(&["--mail"]).await;
    assert!(out.contains("CUT SHORT"), "{out}");
}
