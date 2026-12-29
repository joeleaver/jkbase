//! A keeper, a server and a provider, run for many days on a made-up clock, which goes on
//! during a run with every request the provider gets. The world knows
//! what is true (which copies open, which items live), and after every run checks what must hold
//! whatever happened: [`World::check`].

mod arrivals;
mod daily;
mod damage;
mod disks;
mod fair;
mod faults;
mod hostile;
mod mail;
mod reread;
mod returned;
mod same_file;
mod telling;
mod unsure;

use crate::checker::{Checker, CopyFiles, CopyKind, Good, Outcome as Answer};
use crate::clock::Clock;
use crate::config::Setup;
use crate::fake_s3::{Provider, client};
use crate::run::{Outcome, run, run_by};
use crate::view::DAY;
use async_trait::async_trait;
use jkbase_backup::report::{CopyName, KeeperReport, ReportKey, Subject};
use jkbase_backup::{CopyRecord, CopySchedule, FileRef, FileRole, ItemId, ItemKind, OwnerId};
use jkbase_backup::{RetireNote, Sender, names};
use jkbase_s3::StorageClass;
use jkbase_seal::{DataKey, Encoding, Identity, Recipient};
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A copy opens if its main file starts with `good`; `later` can't be told.
#[derive(Default)]
pub struct Reader {
    pub seen: Mutex<Vec<(CopyKind, usize, Option<u64>)>>,
    /// Which of them were to be read in full.
    pub full: Mutex<Vec<bool>>,
    /// The room the last one's main file took on disk.
    pub took: Mutex<u64>,
    /// A kind it can't check.
    pub unknown: Option<CopyKind>,
    /// Kinds whose checks all come to nothing for now, whatever is in the copy.
    pub down: Vec<CopyKind>,
    /// Those of which it can't read everything in time, but some.
    pub big: Vec<CopyKind>,
    /// How long a check of a `late` copy takes, by the clock the day's hours are counted on.
    pub hangs: Duration,
    /// And of one that starts with `good slow`: with less than that it can't be told.
    pub slow: Duration,
    /// Copies that start with this are like a `late` one for now.
    pub moody: Option<&'static str>,
}

#[async_trait]
impl Checker for Reader {
    fn knows(&self, kind: CopyKind) -> bool {
        self.unknown != Some(kind)
    }

    async fn check(&self, c: CopyFiles<'_>, limit: Duration) -> Answer {
        let seen = (c.kind, c.parts.len(), c.index_seq);
        self.seen.lock().unwrap().push(seen);
        self.full.lock().unwrap().push(c.full);
        *self.took.lock().unwrap() = std::fs::metadata(c.main).unwrap().blocks() * 512;
        let main = std::fs::read(c.main).unwrap();
        let late = self.moody.is_some_and(|m| main.starts_with(m.as_bytes()));
        if self.down.contains(&c.kind) {
            Answer::CouldNotTell("no socket".into())
        } else if c.full && self.big.contains(&c.kind) {
            Answer::TookTooLong("over 5 s".into())
        } else if late || main.starts_with(b"late") {
            spend(self.hangs, limit).await;
            Answer::CouldNotTell("no room for a VM".into())
        } else if main.starts_with(b"good slow") && !spend(self.slow, limit).await {
            Answer::CouldNotTell("out of time".into())
        } else if main.starts_with(b"kills") {
            panic!("killed")
        } else if main.starts_with(b"good") {
            let mail = c.kind == CopyKind::Item(ItemKind::Mail);
            Answer::Good(Good {
                what: if mail { MAIL_SAID } else { "" }.into(),
                newest_may_be_missing: main.starts_with(b"good, cut"),
                whole_store: main.ends_with(b", whole"),
            })
        } else {
            Answer::Bad("it doesn't open\u{1b}".into())
        }
    }
}

/// What a good mail copy's check adds.
const MAIL_SAID: &str = "mail listed";

/// Let `time` go by, but no more than `limit`. Whether that was all of it.
async fn spend(time: Duration, limit: Duration) -> bool {
    if !time.is_zero() {
        tokio::time::pause();
        tokio::time::advance(time.min(limit)).await;
        tokio::time::resume();
    }
    time <= limit
}

/// One nightly copy as the world made it.
#[derive(Clone)]
pub struct Sent {
    pub item: Subject,
    pub name: CopyName,
    pub uploaded: u64,
    pub opens: bool,
    /// Every file a restore of it needs.
    pub files: Vec<(String, String)>,
}

/// Each request of a run takes this long, so that all but the shortest last longer than two
/// clocks may differ.
const PACE: u64 = 7;

pub struct World {
    /// When the last run or tick was: days are counted from there, however long the run took.
    began: u64,
    pub now: u64,
    pub provider: Arc<Provider>,
    pub setup: Setup,
    pub nightly: Sender,
    pub hourly: Sender,
    pub key: DataKey,
    pub reader: Reader,
    /// Its runs have no checker.
    pub unchecked: bool,
    pub sent: Vec<Sent>,
    /// Items the world retired, or that a hostile server managed to: no longer owed anything.
    pub retired: BTreeSet<Subject>,
    pub dir: tempfile::TempDir,
}

pub const START: u64 = 20_000 * DAY + 3 * 3600;

/// A keeper of the buckets at `url`, its state under `dir`.
pub fn setup(url: &str, dir: &std::path::Path) -> Setup {
    let state = dir.join("state");
    std::fs::create_dir_all(state.join("reports")).unwrap();
    Setup {
        nightly: client(url, "nightly"),
        hourly: Some(client(url, "hourly")),
        identity: Identity::generate(),
        signing: ReportKey::generate(),
        report_dir: state.join("reports"),
        state_dir: state,
        deletion: true,
        check_bytes: 1 << 30,
        check_secs: 3600,
        keep_free: 0,
        check_socket: "/nonexistent".into(),
        check_mem_mib: 0,
        discard: BTreeSet::new(),
        expected: Default::default(),
    }
}

impl World {
    pub async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (provider, url) = Provider::serve(START).await;
        let setup = setup(&url, dir.path());
        let recovery = Identity::generate().to_public();
        let to: Vec<Recipient> = vec![setup.identity.to_public(), recovery];
        let sender = |bucket, class| {
            Sender::new(client(&url, bucket), to.clone(), class, dir.path().into()).unwrap()
        };
        Self {
            began: START,
            now: START,
            nightly: sender("nightly", StorageClass::InfrequentAccess),
            hourly: sender("hourly", StorageClass::Standard),
            setup,
            provider,
            key: DataKey::generate(),
            reader: Reader::default(),
            unchecked: false,
            sent: vec![],
            retired: BTreeSet::new(),
            dir,
        }
    }

    pub fn tick(&mut self, secs: u64) {
        let mut s = self.provider.lock();
        s.now = s.now.max(self.began + secs);
        self.now = s.now;
        self.began = s.now;
    }

    pub async fn file(&self, text: &str, role: FileRole) -> FileRef {
        let src = self.dir.path().join("src");
        std::fs::write(&src, text).unwrap();
        let sent = self
            .nightly
            .send_file(&self.key, &src, Encoding::Zstd, role);
        sent.await.unwrap()
    }

    pub async fn list(&self, parts: &[FileRef]) -> FileRef {
        let sent = self.nightly.send_part_list(&self.key, parts.to_vec());
        sent.await.unwrap()
    }

    /// Send a record as it is and note it as a copy that opens or doesn't.
    pub async fn record(&mut self, r: &CopyRecord, parts: &[FileRef], opens: bool) -> Sent {
        let (record, put) = self.nightly.send_record(r).await.unwrap();
        let files = r.files.iter().chain(parts);
        let sent = Sent {
            item: Subject::Item(r.item),
            name: CopyName {
                record,
                version_id: put.version_id,
            },
            uploaded: self.now,
            opens,
            files: files
                .map(|f| (names::object(&f.id), f.version_id.clone()))
                .collect(),
        };
        self.sent.push(sent.clone());
        sent
    }

    /// A database copy: one main file, `text`.
    pub async fn database(&mut self, item: ItemId, text: &str) -> Sent {
        self.database_of(None, item, text).await
    }

    /// A copy of an app's disk: one main file, `text`.
    pub async fn disk(&mut self, item: ItemId, text: &str) -> Sent {
        let main = self.file(text, FileRole::Main).await;
        let r = CopyRecord::new(item, ItemKind::Disk, self.now, vec![main]);
        self.record(&r, &[], text.starts_with("good")).await
    }

    /// A copy of a mail VM's whole disk.
    pub async fn mail(&mut self, item: ItemId, text: &str) -> Sent {
        let main = self.file(text, FileRole::Main).await;
        let r = CopyRecord::new(item, ItemKind::Mail, self.now, vec![main]);
        self.record(&r, &[], text.starts_with("good")).await
    }

    pub async fn database_of(&mut self, owner: Option<OwnerId>, item: ItemId, text: &str) -> Sent {
        let main = self.file(text, FileRole::Main).await;
        let r = CopyRecord::new(item, ItemKind::Database, self.now, vec![main]).owned_by(owner);
        self.record(&r, &[], text.starts_with("good")).await
    }

    /// A copy of a project's files: its index, and lists naming `parts`.
    pub async fn files(
        &mut self,
        item: ItemId,
        seq: u64,
        list: FileRef,
        parts: &[FileRef],
    ) -> Sent {
        let main = self.file(&format!("good {seq}"), FileRole::Main).await;
        let r = CopyRecord::new_files(item, seq, CopySchedule::Nightly, self.now, vec![main, list]);
        self.record(&r, parts, true).await
    }

    pub async fn control(&mut self, text: &str) -> Sent {
        let src = self.dir.path().join("src");
        std::fs::write(&src, text).unwrap();
        let put = self.nightly.send_control_store(&src).await.unwrap();
        let sent = Sent {
            item: Subject::ControlStore,
            name: CopyName {
                record: names::CONTROL_STORE.into(),
                version_id: put.version_id,
            },
            uploaded: self.now,
            opens: text.starts_with("good"),
            files: vec![],
        };
        self.sent.push(sent.clone());
        sent
    }

    pub async fn note(&self, item: ItemId) -> (String, String) {
        let n = RetireNote::new(item, self.now);
        let (key, put) = self.nightly.send_retire_note(&n).await.unwrap();
        (key, put.version_id)
    }

    /// One keeper run, on the provider's clock, which goes on meanwhile.
    pub async fn go(&self) -> anyhow::Result<Outcome> {
        struct Paced<'a>(&'a Provider);
        impl Drop for Paced<'_> {
            fn drop(&mut self) {
                self.0.lock().pace = 0;
            }
        }
        let start = {
            let mut s = self.provider.lock();
            s.pace = PACE;
            s.now
        };
        let _paced = Paced(&self.provider);
        let p = self.provider.clone();
        let clock = Clock::reading(start, move || p.lock().now);
        let checker: Option<&dyn Checker> = (!self.unchecked).then_some(&self.reader);
        run_by(&self.setup, checker, &clock).await
    }

    /// One keeper run, everything that must hold checked after it.
    pub async fn keep(&mut self) -> Outcome {
        self.began = self.provider.lock().now;
        let done = self.go().await.unwrap();
        self.check();
        self.now = self.provider.lock().now;
        done
    }

    /// Run daily for `days` with nothing sent.
    pub async fn quiet(&mut self, days: u64) -> Outcome {
        let mut last = None;
        for _ in 0..days {
            self.tick(DAY);
            last = Some(self.keep().await);
        }
        last.unwrap()
    }

    pub fn there(&self, c: &Sent) -> bool {
        let s = self.provider.lock();
        s.has(&c.name.record, &c.name.version_id)
    }

    /// Whether a restore of `c` would work.
    pub fn whole(&self, c: &Sent) -> bool {
        let s = self.provider.lock();
        s.has(&c.name.record, &c.name.version_id) && c.files.iter().all(|(k, v)| s.has(k, v))
    }

    /// The main rule and its companions, from what the world knows and the provider holds:
    ///
    /// - a copy still there is there with every file it names;
    /// - every copy is there for 30 days, whatever it is;
    /// - of each live item, the newest copy that opens is there however old it is;
    /// - no lock was ever set beyond 30 days, nor any in the hourly bucket.
    pub fn check(&self) {
        for c in &self.sent {
            assert!(
                !self.there(c) || self.whole(c),
                "{} lost files",
                c.name.record
            );
            if c.uploaded + 30 * DAY > self.began {
                assert!(self.whole(c), "{} went early", c.name.record);
            }
            let newer = |o: &&Sent| o.item == c.item && o.opens && o.uploaded > c.uploaded;
            if c.opens && !self.retired.contains(&c.item) && !self.sent.iter().any(|o| newer(&o)) {
                assert!(self.whole(c), "the newest good copy {} went", c.name.record);
            }
        }
        for (key, ahead) in &self.provider.lock().extended {
            assert!(*ahead <= 30 * DAY, "{key} locked for {ahead} s");
            assert!(key.starts_with("nightly/"), "{key} was extended");
        }
    }

    /// The newest report, as the server reads it.
    pub fn report(&self) -> KeeperReport {
        let dir = std::fs::read_dir(&self.setup.report_dir).unwrap();
        let newest = dir.map(|e| e.unwrap().path()).max().unwrap();
        let bytes = std::fs::read(newest).unwrap();
        KeeperReport::verify(&self.setup.signing.verifier(), &bytes).unwrap()
    }
}
