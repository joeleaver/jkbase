//! The segment sender against the in-process versioned S3 (`slow_remote`'s fake), over a real
//! object-store service and control store, with made-up data.

use super::*;
use crate::offsite::files_round::{RoundReport, files_round};
use crate::offsite::send_version::{Sent, send_version};
use crate::slow_remote::keys::MoverKeys;
use crate::slow_remote::tests::fake_s3::FakeS3;
use jkbase_backup::FileRole;
use jkbase_control::backup_keys::BackupKeys;
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::{
    BackupUsage, DEFAULT_QUOTA, DataKeyState, Project, ProjectState, QuotaLimits,
};
use jkbase_objectstore::{PutOptions, StorageClass};
use jkbase_s3::StorageClass as S3Class;
use jkbase_seal::{Encoding, HostKey, Identity, ObjectId};
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::io::StreamReader;

pub(crate) const PROJECT: &str = "proj";
pub(crate) const TENANT: &str = "tenant-f";

pub(crate) struct Rig {
    pub(crate) _dir: tempfile::TempDir,
    pub(crate) control: Store,
    pub(crate) gates: Arc<ProjectWriteGates>,
    pub(crate) svc: Arc<ObjectStoreService>,
    pub(crate) s3: FakeS3,
    pub(crate) sender: Sender,
    pub(crate) keys: Arc<BackupKeys>,
    pub(crate) store: Arc<ObjectStore>,
    pub(crate) state: FilesState,
}

/// Register project `id` of `tenant`, not opted in to off-host backups.
fn add_project(control: &Store, id: &str, tenant: &str) {
    control
        .create_project(&Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some(tenant.into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
}

/// A project (not opted in to off-host backups: its object store is sent regardless) with
/// bucket `bkt`, its service, and a backup bucket.
pub(crate) async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let control = Store::open(&dir.path().join("ctl.redb")).unwrap();
    add_project(&control, PROJECT, TENANT);
    let gates = Arc::new(ProjectWriteGates::default());
    let svc = Arc::new(ObjectStoreService::new(
        dir.path().join("data"),
        control.clone(),
        "storage.test".into(),
        gates.clone(),
    ));
    let store = ObjectStore::open(dir.path().join("data/objectstore").join(PROJECT)).unwrap();
    store.create_bucket("bkt").await.unwrap();
    let s3 = FakeS3::start("jkb-backup").await;
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let recovery = Identity::generate().to_public();
    let sender = Sender::new(
        s3.client(),
        vec![Identity::generate().to_public(), recovery.clone()],
        S3Class::Standard,
        work,
    )
    .unwrap();
    let keys = Arc::new(BackupKeys {
        host_key: HostKey::generate(),
        recovery,
    });
    Rig {
        _dir: dir,
        control,
        gates,
        svc,
        s3,
        sender,
        keys,
        store: Arc::new(store),
        state: FilesState::default(),
    }
}

/// Every part an index copy at `path` names, read back from it.
pub(crate) fn copy_parts(path: &std::path::Path) -> Vec<jkbase_objectstore::ViewPart> {
    jkbase_objectstore::BackupCopyReader::open(path)
        .unwrap()
        .parts(None, usize::MAX)
        .unwrap()
}

/// Run `work` with the clock stopped, and moved on by `by` while the provider holds an upload: the
/// first one after `pass` more. So what outlasts what is the test's to say, however slow the
/// machine. Fails if `work` ends with nothing held. `by` stays under the two minutes without
/// progress that end an upload, which run on the same clock: past it the client waits to try again,
/// on a clock that no longer moves. Whatever never ends fails after a minute of real time.
pub(crate) async fn with_held_put<T>(
    s3: &FakeS3,
    pass: usize,
    by: Duration,
    work: impl Future<Output = T>,
) -> T {
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let mut s = s3.state();
        s.puts_allowed = s.puts + pass;
        s.hold_put = Some((arrived.clone(), release.clone()));
    }
    tokio::time::pause();
    let late = async {
        arrived.notified().await;
        tokio::time::advance(by).await;
        release.notify_one();
        std::future::pending().await
    };
    // A stopped clock jumps to the next timer whenever every task waits: this one never does.
    let since = std::time::Instant::now();
    let awake = async {
        loop {
            assert!(since.elapsed().as_secs() < 60, "the work never ended");
            tokio::task::yield_now().await;
        }
    };
    let out = tokio::select! {
        out = work => out,
        () = late => unreachable!(),
        () = awake => unreachable!(),
    };
    tokio::time::resume();
    assert!(s3.state().hold_put.is_none(), "nothing was sent");
    out
}

impl Rig {
    /// The service's data dir (object-store roots under `objectstore/`).
    pub(crate) fn data_dir(&self) -> std::path::PathBuf {
        self._dir.path().join("data")
    }

    pub(crate) fn inc(&self) -> Incarnation {
        Incarnation {
            id: PROJECT.into(),
            generation: self.control.project_generation(PROJECT).unwrap().unwrap(),
            tenant: Some(TENANT.into()),
        }
    }

    /// The project's data key, confirmed.
    pub(crate) fn confirm_key(&self) -> DataKey {
        let generation = self.inc().generation;
        self.control
            .ensure_project_data_key(
                PROJECT,
                &generation,
                &self.keys.host_key,
                &self.keys.recovery,
            )
            .unwrap();
        let pending = self.control.pending_project_data_keys().unwrap();
        self.control.confirm_project_data_keys(&pending).unwrap();
        let state = self
            .control
            .project_data_key(PROJECT, &generation, &self.keys.host_key)
            .unwrap();
        state.confirmed().unwrap().1
    }

    pub(crate) async fn put(&self, key: &str, body: &[u8], class: StorageClass) {
        let opts = PutOptions {
            storage_class: class,
            ..PutOptions::default()
        };
        self.store
            .put_object_with("bkt", key, body, opts)
            .await
            .unwrap();
    }

    /// Project `id` of `tenant`, with no object store.
    pub(crate) fn add_project(&self, id: &str, tenant: &str) {
        add_project(&self.control, id, tenant);
    }

    /// Project `id` of `tenant`, with an object store and no data key.
    pub(crate) async fn project(&self, id: &str, tenant: &str) -> ObjectStore {
        self.add_project(id, tenant);
        let store = ObjectStore::open(self.data_dir().join("objectstore").join(id)).unwrap();
        store.create_bucket("bkt").await.unwrap();
        store
    }

    pub(crate) async fn round(&mut self) -> RoundReport {
        self.round_with(SendLimits::default()).await
    }

    pub(crate) async fn round_with(&mut self, limits: SendLimits) -> RoundReport {
        let keys = MoverKeys::of(&self.keys);
        let ctx = FilesCtx {
            control: &self.control,
            sender: &self.sender,
            limits,
            file_charge: 0,
        };
        files_round(ctx, keys, &self.svc, &mut self.state)
            .await
            .unwrap()
    }

    /// One pass of `send_project` under the project's gate.
    pub(crate) async fn pass(&mut self, key: &DataKey) -> SendReport {
        let gate = self.gates.try_enter(PROJECT).unwrap();
        let inc = self.inc();
        let ctx = FilesCtx {
            control: &self.control,
            sender: &self.sender,
            limits: SendLimits::default(),
            file_charge: 0,
        };
        send_project(
            ctx,
            &self.svc,
            &self.store,
            &inc,
            key,
            &gate,
            &mut self.state,
        )
        .await
        .unwrap()
    }

    /// The backup bucket's object names, in order.
    pub(crate) fn names(&self) -> Vec<String> {
        self.s3.state().objects.keys().cloned().collect()
    }

    /// Versions stored at the provider, all names together.
    pub(crate) fn versions(&self) -> usize {
        self.s3.state().versions()
    }

    pub(crate) fn usage(&self) -> BackupUsage {
        self.control
            .backup_usage(LedgerOwner::Tenant(TENANT), super::super::now_unix())
            .unwrap()
    }

    /// Every named segment, as the copy view reports it.
    pub(crate) async fn view(&self) -> Vec<jkbase_objectstore::ViewPart> {
        let dst = self
            ._dir
            .path()
            .join(format!("view-{}", ObjectId::random().to_hex()));
        std::fs::create_dir(&dst).unwrap();
        self.store
            .backup_snapshot(&dst.join("ix.redb"))
            .await
            .unwrap();
        let parts = copy_parts(&dst.join("ix.redb"));
        std::fs::remove_dir_all(&dst).unwrap();
        parts
    }

    /// Each one's `(segment, file id)`.
    pub(crate) async fn parts(&self) -> Vec<(String, String)> {
        let parts = self.view().await;
        parts
            .into_iter()
            .map(|p| (p.segment, p.sent.file_id))
            .collect()
    }

    /// The ledger's named total equals the engine's, nothing is booked, and the provider's
    /// names are each `o/<32 hex>`, distinct, none a segment id.
    pub(crate) async fn assert_settled(&self) {
        let (bytes, files) = self.store.backup_named().await.unwrap();
        let u = self.usage();
        assert_eq!(
            (u.named.bytes, u.named.files),
            (bytes, files),
            "ledger named"
        );
        assert_eq!(
            (u.reserved.bytes, u.reserved.files),
            (0, 0),
            "nothing booked"
        );
        let parts = self.parts().await;
        for name in self.names() {
            let hex = name.strip_prefix("o/").unwrap_or_else(|| panic!("{name}"));
            assert!(ObjectId::from_hex(hex).is_ok(), "{name}");
            assert!(
                parts.iter().all(|(seg, _)| !name.contains(seg.as_str())),
                "{name}"
            );
        }
        assert!(self.store.pending_sends(None, 10).await.unwrap().is_empty());
    }
}

/// A round sends every queued version, a standard one and an empty slow one alike, one file
/// per segment under its own random id, names each, and books the totals; the slow one with
/// bytes is the mover's. A second round sends nothing more. Each file is exactly its segment
/// sealed under its id.
#[tokio::test]
async fn a_round_sends_and_names_every_queued_version() {
    let mut r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"alpha", StorageClass::Standard).await;
    r.put("b", &vec![7u8; 200_000], StorageClass::Standard)
        .await;
    r.put("empty", b"", StorageClass::StandardIa).await;
    r.put("slow", b"for the mover", StorageClass::StandardIa)
        .await;
    let report = r.round().await;
    assert_eq!(report.passes, 1);
    assert!(!report.keys_pending);
    let parts = r.parts().await;
    assert_eq!(parts.len(), 3, "a, b, empty: {parts:?}");
    let mut names: Vec<_> = parts.iter().map(|(_, f)| format!("o/{f}")).collect();
    names.sort();
    assert_eq!(r.names(), names, "one file per named segment, nothing else");
    assert_eq!(r.store.backup_named().await.unwrap().1, 3);
    assert!(r.store.next_backup_batch(10).await.unwrap().is_empty());
    r.assert_settled().await;

    let before = r.versions();
    r.round().await;
    assert_eq!(r.versions(), before, "nothing new to send");

    // The provider holds what the segment seals to, byte for byte.
    let view = r._dir.path().join("check");
    std::fs::create_dir(&view).unwrap();
    r.store
        .backup_snapshot(&view.join("ix.redb"))
        .await
        .unwrap();
    for p in &copy_parts(&view.join("ix.redb")) {
        let seg = jkbase_objectstore::SegRef::local(p.segment.clone(), p.sent.data_size);
        let src = StreamReader::new(r.store.local_source(&seg).await.unwrap());
        let id = ObjectId::from_hex(&p.sent.file_id).unwrap();
        let f = r
            .sender
            .verify_stream(
                &key,
                id,
                &p.sent.version_id,
                src,
                seg.size,
                Encoding::None,
                FileRole::Part,
            )
            .await
            .unwrap()
            .expect("the provider holds the sealed segment");
        assert_eq!(sent_segment(&f), p.sent);
    }
}

/// A project not opted in is still sent: the local object store is always backed up
/// (`offsite_backup` gates only data disks).
#[tokio::test]
async fn a_project_not_opted_in_is_still_sent() {
    let mut r = rig().await;
    let project = r.control.get_project(PROJECT).unwrap().unwrap();
    assert!(!project.offsite_backup);
    r.confirm_key();
    r.put("a", b"alpha", StorageClass::Standard).await;
    let report = r.round().await;
    assert_eq!((report.passes, report.keys_pending), (1, false));
    assert_eq!(r.names().len(), 1);
    assert!(r.store.next_backup_batch(10).await.unwrap().is_empty());
    r.assert_settled().await;
}

/// With no confirmed data key nothing is sealed: the first round mints one (pending) and
/// asks for the control-store copy; a pending key still sends nothing; once confirmed, the
/// next round sends.
#[tokio::test]
async fn a_pending_data_key_sends_nothing() {
    let mut r = rig().await;
    r.put("a", b"alpha", StorageClass::Standard).await;
    let first = r.round().await;
    assert!(first.keys_pending, "minted, waiting for confirmation");
    let generation = r.inc().generation;
    let state = || {
        r.control
            .project_data_key(PROJECT, &generation, &r.keys.host_key)
            .unwrap()
    };
    assert!(matches!(state(), DataKeyState::Pending { .. }));
    assert!(r.round().await.keys_pending);
    assert!(r.names().is_empty(), "nothing sealed under a pending key");
    r.confirm_key();
    let third = r.round().await;
    assert_eq!((third.passes, third.keys_pending), (1, false));
    assert_eq!(r.names().len(), 1);
    r.assert_settled().await;
}

/// A version that doesn't fit its owner's limit is not sent, nor any after it: the refusal
/// is recorded, nothing is booked or named. Room made later lets it go.
#[tokio::test]
async fn a_version_over_the_limit_sends_nothing() {
    let mut r = rig().await;
    let key = r.confirm_key();
    let small = QuotaLimits {
        storage_bytes_max: 100,
        ..DEFAULT_QUOTA
    };
    r.control.set_quota(PROJECT, &small).unwrap();
    r.put("big", &vec![1u8; 500], StorageClass::Standard).await;
    r.put("tiny", b"t", StorageClass::Standard).await;
    let report = r.pass(&key).await;
    assert_eq!(report.refused, Some(jkbase_seal::sealed_len(500).unwrap()));
    assert_eq!((report.named, report.files), (0, 0));
    assert!(r.names().is_empty(), "nothing sent");
    let u = r.usage();
    assert!(u.state.last_refused > 0, "refusal recorded");
    assert_eq!((u.reserved.bytes, u.reserved.files), (0, 0));
    assert_eq!(
        r.store.next_backup_batch(10).await.unwrap().len(),
        2,
        "both wait, oldest first"
    );

    r.control.set_quota(PROJECT, &DEFAULT_QUOTA).unwrap();
    let report = r.pass(&key).await;
    assert_eq!((report.refused, report.named), (None, 2));
    r.assert_settled().await;
}

/// A version whose segment an overwrite reclaimed before its read is gone, not failed: its
/// journal row is dropped (nothing was read, so nothing can be at the provider), and the engine,
/// which knows it is no longer live, marks nothing unreadable.
#[tokio::test]
async fn a_reclaimed_segment_is_gone_not_failed() {
    let r = rig().await;
    let key = r.confirm_key();
    r.put("a", b"alpha", StorageClass::Standard).await;
    let job = r.store.next_backup_batch(1).await.unwrap().remove(0);
    r.put("a", b"newer", StorageClass::Standard).await;
    let mut report = SendReport::default();
    let sent = send_version(&r.sender, &r.store, &key, job.clone(), &mut report).await;
    assert!(
        matches!(&sent, Ok(Sent::Unread(u)) if u.error.kind() == std::io::ErrorKind::NotFound),
        "{sent:?}"
    );
    assert!(!r.store.note_unreadable(&job, Some(1)).await.unwrap());
    assert_eq!(r.store.waiting_files().await.unwrap().unreadable, 0);
    assert_eq!(report, SendReport::default(), "nothing was sent");
    assert!(r.names().is_empty());
    assert!(r.store.pending_sends(None, 10).await.unwrap().is_empty());
}
