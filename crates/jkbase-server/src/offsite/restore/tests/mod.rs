//! Hand restores of real copies (the files sender's and the index copier's) from in-process
//! versioned buckets, into a real data dir, with made-up data.

mod abandon;
pub(in crate::offsite) mod command;
mod crash;
mod damaged;
mod disk;
mod refuse;
mod round_trip;

use super::super::files_copy::{self, CopyCtx, FILES_ITEM};
use super::super::files_send::tests::{PROJECT, Rig, TENANT, rig};
use super::super::now_unix;
use super::*;
use crate::slow_remote::config::Target;
use crate::slow_remote::keys::MoverKeys;
use crate::slow_remote::mover::{MoverCtx, PassLimits, move_project};
use crate::slow_remote::provider_check::RESTORE_MARKER;
use crate::slow_remote::stats::SlowStats;
use crate::slow_remote::tests::fake_s3::FakeS3;
use futures_util::TryStreamExt;
use jkbase_backup::names::OBJECTS;
use jkbase_backup::record::open_record;
use jkbase_backup::{CopyRecord, FileRole, ItemId, ItemKind, Sender, fetch_envelope};
use jkbase_control::backup_keys::BackupKeys;
use jkbase_control::store::{BackupCopy, BackupUsage, CopySchedule, Project, ProjectState};
use jkbase_objectstore::{BackupCopyReader, StorageClass};
use jkbase_s3::StorageClass as S3Class;
use jkbase_seal::DataKey;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Every object of a root: `bucket/key` to its ETag and bytes.
pub(in crate::offsite) type Contents = BTreeMap<String, (String, Vec<u8>)>;

/// A project as its server runs it, copied to a nightly and an hourly bucket and moving its slow
/// objects to a slow target.
pub(in crate::offsite) struct Up {
    pub(in crate::offsite) r: Rig,
    pub(in crate::offsite) hourly: Sender,
    pub(in crate::offsite) hourly_s3: FakeS3,
    pub(in crate::offsite) slow_s3: FakeS3,
    pub(in crate::offsite) recovery: Identity,
}

/// The same host with its server stopped: only files, the control store and the buckets.
pub(in crate::offsite) struct Down {
    _dir: tempfile::TempDir,
    data: PathBuf,
    control: Store,
    s3: FakeS3,
    pub(in crate::offsite) hourly_s3: FakeS3,
    pub(in crate::offsite) slow_s3: FakeS3,
    keys: Arc<BackupKeys>,
    pub(in crate::offsite) recovery: Identity,
    sender: Sender,
    work: PathBuf,
}

pub(in crate::offsite) async fn up() -> Up {
    let mut r = rig().await;
    let recovery = Identity::generate();
    r.keys = Arc::new(BackupKeys {
        host_key: HostKey::create_file(&r.data_dir().with_file_name("host.key")).unwrap(),
        recovery: recovery.to_public(),
    });
    let work = r.data_dir().with_file_name("work");
    let to = || vec![Identity::generate().to_public(), recovery.to_public()];
    r.sender = Sender::new(r.s3.client(), to(), S3Class::Standard, work.clone()).unwrap();
    let hourly_s3 = FakeS3::start("jkb-hourly").await;
    let hourly = Sender::new(hourly_s3.client(), to(), S3Class::Standard, work).unwrap();
    Up {
        r,
        hourly,
        hourly_s3,
        slow_s3: FakeS3::start("jkb-slow").await,
        recovery,
    }
}

fn slow_targets(s3: &FakeS3, work: &Path) -> SlowTargets {
    let t = Target {
        name: "use".into(),
        client: s3.client(),
    };
    SlowTargets::new(vec![t], work.to_path_buf()).unwrap()
}

impl Up {
    pub(in crate::offsite) fn work(&self) -> PathBuf {
        self.r.data_dir().with_file_name("work")
    }

    /// The live root.
    pub(in crate::offsite) fn root(&self) -> PathBuf {
        self.r.data_dir().join("objectstore").join(PROJECT)
    }

    fn item(&self) -> ItemId {
        let generation = self.r.inc().generation;
        self.r
            .control
            .backup_item(PROJECT, &generation, ItemKind::Files, FILES_ITEM)
            .unwrap()
    }

    /// Put `keys` and send their files, so a copy names them.
    pub(in crate::offsite) async fn put_sent(&mut self, keys: &[&str]) {
        self.r.confirm_key();
        for k in keys {
            let body = format!("body of {k}");
            self.r.put(k, body.as_bytes(), StorageClass::Standard).await;
        }
        self.r.round().await;
    }

    /// Put `key` in the slow class and move it to the slow target.
    pub(in crate::offsite) async fn put_moved(&self, key: &str, body: &[u8]) {
        self.r.confirm_key();
        self.r.put(key, body, StorageClass::StandardIa).await;
        let ctx = MoverCtx {
            control: &self.r.control,
            gates: &self.r.gates,
            targets: &slow_targets(&self.slow_s3, &self.work()),
            stats: &SlowStats::default(),
            limits: PassLimits::default(),
            stop: &Default::default(),
        };
        let keys = MoverKeys::of(&self.r.keys);
        move_project(ctx, &self.r.store, PROJECT, Some(keys), None)
            .await
            .unwrap();
        assert!(self.slow_s3.state().versions() > 0);
    }

    async fn copy_under(&self, key: &DataKey, schedule: CopySchedule) -> BackupCopy {
        let copies = || self.r.control.list_backup_copies(&self.item()).unwrap();
        let before = copies();
        let work = self.work();
        let ctx = CopyCtx {
            // Several lists, and several pages of parts.
            list_entries: 2,
            page: 2,
            ..CopyCtx::new(&self.r.control, &self.r.sender, Some(&self.hourly), &work)
        };
        let generation = self.r.inc().generation;
        files_copy::copy(ctx, &self.r.store, &self.item(), &generation, key, schedule)
            .await
            .unwrap();
        let mut new = copies();
        new.retain(|c| !before.contains(c));
        assert_eq!(new.len(), 1);
        new.remove(0)
    }

    pub(in crate::offsite) async fn copy(&self, schedule: CopySchedule) -> BackupCopy {
        self.copy_under(&self.r.confirm_key(), schedule).await
    }

    fn stop(self) -> Down {
        let (data, work) = (self.r.data_dir(), self.work());
        let Rig {
            _dir,
            control,
            s3,
            sender,
            keys,
            ..
        } = self.r;
        Down {
            _dir,
            data,
            control,
            s3,
            hourly_s3: self.hourly_s3,
            slow_s3: self.slow_s3,
            keys,
            recovery: self.recovery,
            sender,
            work,
        }
    }
}

impl Down {
    fn live(&self) -> PathBuf {
        self.data.join("objectstore").join(PROJECT)
    }

    fn marker(&self) -> PathBuf {
        self.data.join("objectstore").join(RESTORE_MARKER)
    }

    fn host(&self) -> Opener {
        Opener::Host(HostKey::load(&self.data.with_file_name("host.key")).unwrap())
    }

    fn recovery(&self) -> Opener {
        Opener::Recovery(self.recovery_key())
    }

    fn recovery_key(&self) -> Identity {
        Identity::from_file_text(&self.recovery.to_secret_string()).unwrap()
    }

    async fn run(&self, opener: &Opener, req: Request<'_>) -> Result<Outcome> {
        let targets = slow_targets(&self.slow_s3, &self.work);
        let (nightly, hourly) = (self.s3.client(), self.hourly_s3.client());
        let from = Sources {
            nightly: &nightly,
            hourly: Some(&hourly),
            slow: Some(&targets),
        };
        restore(&self.control, &self.data, from, opener, req).await
    }

    async fn restored(&self, opener: &Opener, copy: &BackupCopy) -> Report {
        match self.run(opener, request(copy)).await.unwrap() {
            Outcome::Restored(r) => r,
            o => panic!("{o:?}"),
        }
    }

    /// A refused restore: its error, having changed nothing live.
    async fn refused(&self, opener: &Opener, req: Request<'_>) -> String {
        let before = contents(&self.live()).await;
        let e = self.run(opener, req).await.unwrap_err();
        assert!(!self.marker().exists());
        assert_eq!(contents(&self.live()).await, before);
        format!("{e:#}")
    }

    async fn record(&self, s3: &FakeS3, copy: &BackupCopy) -> CopyRecord {
        let r = &copy.record;
        let sealed = fetch_envelope(&s3.client(), &r.name, &r.version_id)
            .await
            .unwrap();
        open_record(&self.recovery, &sealed).unwrap()
    }

    /// The bucket name of the file holding `key`'s first segment.
    fn part_name(&self, key: &str) -> String {
        let ix = BackupCopyReader::open(&ObjectStore::index_path(&self.live())).unwrap();
        let all = ix.parts(None, usize::MAX).unwrap();
        drop(ix);
        let body = format!("body of {key}");
        let p = all
            .iter()
            .find(|p| {
                let f = ObjectStore::segment_path(&self.live(), &p.segment).unwrap();
                std::fs::read(f).unwrap() == body.as_bytes()
            })
            .unwrap();
        format!("{OBJECTS}{}", p.sent.file_id)
    }

    /// The names of `copy`'s part lists.
    async fn list_names(&self, s3: &FakeS3, copy: &BackupCopy) -> Vec<String> {
        let rec = self.record(s3, copy).await;
        let lists = rec.files.iter().filter(|f| f.role == FileRole::PartList);
        lists.map(|f| format!("{OBJECTS}{}", f.id)).collect()
    }

    /// Delete the project as the server does, and register its name again for `tenant`.
    fn recreate(&self, tenant: &str) {
        self.control.tombstone_project(PROJECT).unwrap().unwrap();
        self.control.clear_project_tombstone(PROJECT).unwrap();
        std::fs::remove_dir_all(self.live()).unwrap();
        let p = Project {
            id: PROJECT.into(),
            name: PROJECT.into(),
            tenant_id: Some(tenant.into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        };
        self.control.create_project(&p).unwrap();
    }

    fn usage(&self) -> BackupUsage {
        let owner = jkbase_control::store::LedgerOwner::Tenant(TENANT);
        self.control.backup_usage(owner, now_unix()).unwrap()
    }

    /// What the ledger says `PROJECT` keeps off-host, against the live index's own count.
    async fn assert_named_total(&self) {
        let store = ObjectStore::open(self.live()).unwrap();
        assert_eq!(
            self.usage().named.bytes,
            store.backup_named().await.unwrap().0
        );
    }
}

fn request(copy: &BackupCopy) -> Request<'_> {
    Request {
        project: PROJECT,
        record: &copy.record.name,
        allow_missing: false,
        now: now_unix(),
        confirm: &|_| Ok(()),
        disk: &Free::at,
        crash_after: None,
    }
}

async fn crash(d: &Down, copy: &BackupCopy, at: Step) {
    let req = Request {
        crash_after: Some(at),
        ..request(copy)
    };
    let e = d.run(&d.host(), req).await.unwrap_err();
    assert!(e.to_string().contains("crashed after"), "{e:#}");
}

/// Flip a byte in the middle of `name`'s only version: same size, so only a hash can tell.
fn tamper(s3: &FakeS3, name: &str) {
    let mut s = s3.state();
    let data = s.only_version(name).data.as_mut().unwrap();
    let mid = data.len() / 2;
    data[mid] ^= 1;
}

fn lose(s3: &FakeS3, name: &str) {
    s3.state().objects.remove(name).expect("held");
}

/// Everything local in the root at `root` (empty if there is none).
pub(in crate::offsite) async fn contents(root: &Path) -> Contents {
    let mut out = Contents::new();
    if !ObjectStore::index_path(root).exists() {
        return out;
    }
    let s = ObjectStore::open(root).unwrap();
    for b in s.list_buckets().await.unwrap() {
        for m in s.list_objects(&b, "", None, 1000).await.unwrap().objects {
            if m.storage_class != StorageClass::Standard {
                continue;
            }
            let (m, body) = s.get_object(&b, &m.key).await.unwrap();
            let chunks: Vec<_> = body
                .open(0, m.size)
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            out.insert(format!("{b}/{}", m.key), (m.etag, chunks.concat()));
        }
    }
    out
}

pub(in crate::offsite) fn keys(c: &Contents) -> Vec<&str> {
    c.keys().map(String::as_str).collect()
}
