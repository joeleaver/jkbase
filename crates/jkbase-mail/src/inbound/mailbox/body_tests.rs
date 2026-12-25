use std::path::Path;
use std::sync::Arc;

use jkbase_common::mail_inbound::DeliverResponse;

use super::super::dispatch::SELDOM;
use super::super::script::{Meets, Script, open, spool, taken};
use super::super::spool::{MailboxSpool, mailbox_key};
use super::*;

struct Case {
    dir: tempfile::TempDir,
    s: Arc<MailboxSpool>,
    p: Arc<Script>,
}

impl Case {
    /// `in_01` for `a`, spooled as `mmm`; the file then holds `now`.
    async fn new(now: &[u8]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path()).await;
        let to = [taken("p", "a")];
        let spooled = spool(&s, "in_01", &to, b"mmm".to_vec(), now_unix());
        spooled.await.unwrap();
        let p = Arc::new(Script::default());
        // As the server does with bytes that aren't those it was told of.
        p.meets("a", Meets::Status(400));
        let c = Self { dir, s, p };
        c.holds(now);
        c
    }

    fn holds(&self, bytes: &[u8]) {
        std::fs::write(self.file(), bytes).unwrap();
    }

    fn file(&self) -> std::path::PathBuf {
        self.path().join("bodies/in_01")
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    async fn env(&self) -> MailboxEnvelope {
        self.s.get("in_01").await.unwrap().unwrap()
    }

    /// The copy's time has come a minute later, and its damage was found `ago` seconds sooner still.
    async fn look(&self, ago: u64) {
        if let Some(e) = self.s.get("in_01").await.unwrap() {
            if let Some(d) = e.body_damage {
                let (since, last) = (d.since - ago - APART, d.last - APART);
                let damage = Some(Damage { since, last, ..d });
                self.s.body_damaged("in_01", damage).await.unwrap();
            }
            let key = mailbox_key(&e.copies[0].mailbox);
            self.s.keep_copy("in_01", &key, 0, None).await.unwrap();
        }
        MailboxDispatcher::new(self.s.clone(), self.p.clone())
            .settle()
            .await;
    }

    fn told_lost(&self) -> usize {
        let offered = self.p.offered.lock().unwrap();
        offered.iter().filter(|(m, ..)| m.body_lost).count()
    }
}

/// Another length, or other bytes: after so many looks and so long it ends as a missing one does.
#[tokio::test]
async fn a_damaged_message_is_lost_after_an_hour_and_some_looks() {
    for now in [&b"mm"[..], b"mmmm", b"", b"mmn"] {
        let c = Case::new(now).await;
        for tries in 1..DAMAGED_TRIES {
            c.look(if tries == 1 { 0 } else { LOST_AFTER }).await;
            let e = c.env().await;
            assert_eq!(e.body_damage.unwrap().tries, tries, "{now:?}");
            let ahead = e.copies[0].next_attempt_unix - now_unix();
            assert!(ahead <= backoff(tries - 1), "{now:?}: {ahead}");
        }
        assert_eq!(c.told_lost(), 0, "{now:?}");
        // The server's word ends it, as with any lost one; no other does.
        c.look(LOST_AFTER).await;
        assert_eq!(c.told_lost(), 1, "{now:?}");
        let ahead = c.env().await.copies[0].next_attempt_unix - now_unix();
        assert!((SELDOM - 5..=SELDOM).contains(&ahead));
        c.p.meets("a", Meets::Says(DeliverResponse::Lost));
        c.look(0).await;
        assert!(c.s.all().await.unwrap().is_empty());
        // Only bytes that looked right were ever offered as the message.
        let offered = c.p.offered.lock().unwrap();
        let whole = offered.iter().filter(|(m, ..)| !m.body_lost).count();
        assert_eq!(whole, usize::from(now.len() == 3));
    }
}

/// The upload breaks off over the file, which says nothing of the server: that is a look too.
#[tokio::test]
async fn one_cut_short_on_its_way_is_damaged() {
    let c = Case::new(b"mmm").await;
    c.p.meets("a", Meets::Says(DeliverResponse::Delivered));
    *c.p.cuts.lock().unwrap() = Some(c.file());
    c.look(0).await;
    assert_eq!(c.env().await.body_damage.map(|d| d.tries), Some(1));
    c.holds(b"mmm");
    c.look(0).await;
    assert!(c.s.all().await.unwrap().is_empty());
}

/// All who were to get the message look at its one file, one after the other: that is one look.
#[tokio::test]
async fn the_copies_of_one_message_dont_add_up() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path()).await;
    let to: Vec<_> = (0..2 * DAMAGED_TRIES)
        .map(|i| taken("p", &format!("m{i}")))
        .collect();
    let spooled = spool(&s, "in_01", &to, b"mmm".to_vec(), now_unix());
    spooled.await.unwrap();
    std::fs::write(dir.path().join("bodies/in_01"), b"mm").unwrap();
    // A clock that leapt a day ahead after the first look must not make a loss of the others.
    let d = MailboxDispatcher::new(s.clone(), Arc::new(Script::default()));
    let e = s.get("in_01").await.unwrap().unwrap();
    d.message(&e, &e.copies[0]).await.unwrap();
    let first = s.get("in_01").await.unwrap().unwrap().body_damage.unwrap();
    let (since, last) = (first.since - 86400, first.last - 86400);
    let leapt = Damage {
        since,
        last,
        ..first
    };
    s.body_damaged("in_01", Some(leapt)).await.unwrap();
    for i in 0..to.len() {
        let e = s.get("in_01").await.unwrap().unwrap();
        let found = d.message(&e, &e.copies[i]).await.unwrap();
        assert!(matches!(found, Message::NotNow(_)));
    }
    let e = s.get("in_01").await.unwrap().unwrap();
    assert_eq!(e.body_damage.unwrap().tries, 2);
}

/// A disk that comes and goes: only looks one after the other count, also if the file goes bad again on
/// the very try that found it right.
#[tokio::test]
async fn one_that_was_right_in_between_starts_anew() {
    let c = Case::new(b"mm").await;
    for _ in 1..DAMAGED_TRIES {
        c.look(0).await;
    }
    c.holds(b"mmm");
    *c.p.cuts.lock().unwrap() = Some(c.file());
    c.look(LOST_AFTER).await;
    assert_eq!(c.env().await.body_damage.map(|d| d.tries), Some(1));
    assert_eq!(c.told_lost(), 0);
}

/// Many looks in a short time are no loss: whatever it is may pass.
#[tokio::test]
async fn it_takes_the_hour_too() {
    let c = Case::new(b"mm").await;
    for _ in 0..2 * DAMAGED_TRIES {
        c.look(0).await;
    }
    assert_eq!(c.told_lost(), 0);
    // Across a restart as well.
    let e = c.env().await;
    let Case { dir, s, p } = c;
    drop(s);
    let s = open(dir.path()).await;
    assert_eq!(s.get("in_01").await.unwrap().unwrap(), e);
    let c = Case { dir, s, p };
    c.look(LOST_AFTER).await;
    assert_eq!(c.told_lost(), 1);
}

#[tokio::test]
async fn one_that_is_right_again_is_delivered() {
    let c = Case::new(b"mmn").await;
    for _ in 0..2 * DAMAGED_TRIES {
        c.look(0).await;
    }
    c.holds(b"mmm");
    c.look(LOST_AFTER).await;
    // This server refuses it still; but nothing is wrong with the file.
    let e = c.env().await;
    assert_eq!((e.body_damage, c.told_lost()), (None, 0));
    c.p.meets("a", Meets::Says(DeliverResponse::Delivered));
    c.look(0).await;
    assert!(c.s.all().await.unwrap().is_empty() && c.told_lost() == 0);
}

/// A file that can't be read, before or after it was found damaged, counts for nothing.
#[tokio::test]
async fn one_that_cant_be_read_is_neither() {
    let c = Case::new(b"mm").await;
    c.look(0).await;
    let before = c.env().await.body_damage;
    assert_eq!(before.unwrap().tries, 1);
    // Reading a directory is an error, whoever asks. It has the length on record.
    std::fs::remove_file(c.file()).unwrap();
    std::fs::create_dir(c.file()).unwrap();
    let mut e = c.env().await;
    e.size = std::fs::metadata(c.file()).unwrap().len();
    let d = MailboxDispatcher::new(c.s.clone(), c.p.clone());
    for _ in 0..2 * DAMAGED_TRIES {
        let found = d.message(&e, &e.copies[0]).await.unwrap();
        assert!(matches!(found, Message::NotNow(_)));
        assert_eq!(d.doubt(&e).await, None);
    }
    assert_eq!(c.env().await.body_damage, before);
}

/// All of them gone at once is no loss of each: the spool isn't opened, so that somebody looks.
#[tokio::test]
async fn a_spool_whose_bodies_are_all_gone_isnt_opened() {
    let c = Case::new(b"mmm").await;
    let Case { dir, s, .. } = c;
    drop(s);
    let (bodies, away) = (dir.path().join("bodies"), dir.path().join("away"));
    std::fs::rename(&bodies, &away).unwrap();
    for _ in 0..2 {
        let budget = crate::spool_budget::SpoolBudget::unlimited();
        assert!(MailboxSpool::open(dir.path(), budget).await.is_err());
        assert!(!bodies.exists());
    }
    std::fs::rename(&away, &bodies).unwrap();
    let s = open(dir.path()).await;
    assert_eq!(s.read_body("in_01").await.unwrap(), b"mmm");
}
