//! The slow tier's remote side against an in-process versioned S3 ([`fake_s3`]): two
//! targets, so the second-copy paths stay tested while a host runs one.

mod drainer;
pub(crate) mod fake_s3;
mod live;
mod mover;
mod passes;
mod provider_check;
mod reader;
mod release;

use super::config::{SlowTargets, Target};
use super::keys::MoverKeys;
use super::mover::{MoveReport, MoverCtx, PassLimits, move_project};
use super::reader::RemoteSegments;
use super::release::{ReleaseCtx, ReleaseReport, ReleaseRetries, release_confirmed};
use super::stats::SlowStats;
use fake_s3::FakeS3;
use jkbase_control::backup_keys::BackupKeys;
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::{Project, ProjectState, Store};
use jkbase_objectstore::{ObjectStore, OpenOptions, PutOptions, StorageClass};
use jkbase_seal::{HostKey, Identity};
use std::path::PathBuf;
use std::sync::Arc;

pub(super) const PROJECT: &str = "proj";
pub(super) const TENANT: &str = "tenant-x";

pub(super) struct Rig {
    pub(super) dir: PathBuf,
    pub(super) control: Store,
    pub(super) gates: Arc<ProjectWriteGates>,
    pub(super) keys: Arc<BackupKeys>,
    pub(super) s3: Vec<FakeS3>,
    pub(super) targets: Arc<SlowTargets>,
    pub(super) stats: Arc<SlowStats>,
    pub(super) store: ObjectStore,
    /// The release's backoff, kept across [`Rig::release`] calls as the scheduler keeps it.
    pub(super) retries: tokio::sync::Mutex<ReleaseRetries>,
    /// The mover's shutdown token.
    pub(super) stop: tokio_util::sync::CancellationToken,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("jkb-slowremote-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A project with a confirmed data key, its store (remote reads go through
/// [`RemoteSegments`]), bucket `bkt`, and `copies` fake targets (`use`, `usw`).
pub(super) async fn rig(tag: &str, copies: usize) -> Rig {
    let mut s3 = Vec::new();
    let mut targets = Vec::new();
    for name in ["use", "usw"].into_iter().take(copies) {
        let f = FakeS3::start(&format!("jkb-slow-{name}")).await;
        targets.push(Target {
            name: name.into(),
            client: f.client(),
        });
        s3.push(f);
    }
    rig_with(tag, targets, s3).await
}

/// [`rig`] over the given targets (`s3`: the fakes behind them, if any).
pub(super) async fn rig_with(tag: &str, targets: Vec<Target>, s3: Vec<FakeS3>) -> Rig {
    rig_metered(tag, targets, s3, None).await
}

/// [`rig_with`], reads reporting to `meter`.
pub(super) async fn rig_metered(
    tag: &str,
    targets: Vec<Target>,
    s3: Vec<FakeS3>,
    meter: Option<Arc<dyn super::reader::ReadMeter>>,
) -> Rig {
    let dir = tmp(tag);
    let control = Store::open(&dir.join("ctl.redb")).unwrap();
    control
        .create_project(&Project {
            id: PROJECT.into(),
            name: PROJECT.into(),
            tenant_id: Some(TENANT.into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    let work = dir.join("work");
    super::config::prepare_work_dir(&work).unwrap();
    let targets = Arc::new(SlowTargets::new(targets, work).unwrap());
    let keys = Arc::new(BackupKeys {
        host_key: HostKey::generate(),
        recovery: Identity::generate().to_public(),
    });
    let stats = Arc::new(SlowStats::default());
    let reader = RemoteSegments::new(
        PROJECT.into(),
        control.clone(),
        keys.clone(),
        targets.clone(),
        stats.clone(),
        meter,
    );
    let opts = OpenOptions {
        remote_reader: Some(Arc::new(reader)),
        on_remote_retired: None,
    };
    let store = ObjectStore::open_with(dir.join("objectstore").join(PROJECT), opts).unwrap();
    store.create_bucket("bkt").await.unwrap();
    Rig {
        dir,
        control,
        gates: Arc::new(ProjectWriteGates::default()),
        keys,
        s3,
        targets,
        stats,
        store,
        retries: Default::default(),
        stop: Default::default(),
    }
}

impl Rig {
    pub(super) fn keys(&self) -> MoverKeys<'_> {
        MoverKeys::of(&self.keys)
    }

    pub(super) fn ctx(&self) -> MoverCtx<'_> {
        MoverCtx {
            control: &self.control,
            gates: &self.gates,
            targets: &self.targets,
            stats: &self.stats,
            limits: PassLimits::default(),
            stop: &self.stop,
        }
    }

    /// Mint the project's data key and confirm it, as a backup round would.
    pub(super) fn confirm_key(&self) {
        let generation = self.control.project_generation(PROJECT).unwrap().unwrap();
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
    }

    pub(super) async fn put_slow(&self, key: &str, body: &[u8]) {
        let opts = PutOptions {
            storage_class: StorageClass::StandardIa,
            ..PutOptions::default()
        };
        self.store
            .put_object_with("bkt", key, body, opts)
            .await
            .unwrap();
    }

    pub(super) async fn move_all(&self) -> MoveReport {
        move_project(self.ctx(), &self.store, PROJECT, Some(self.keys()), None)
            .await
            .unwrap()
    }

    /// [`release_confirmed`] under the project's data key, now.
    pub(super) async fn release(&self, confirmed: Option<u64>) -> anyhow::Result<ReleaseReport> {
        self.release_at(confirmed, super::now_secs()).await
    }

    /// [`release_confirmed`] as if at unix secs `now`.
    pub(super) async fn release_at(
        &self,
        confirmed: Option<u64>,
        now: u64,
    ) -> anyhow::Result<ReleaseReport> {
        let key = super::keys::reading_key(&self.control, PROJECT, &self.keys.host_key)?;
        let mut retries = self.retries.lock().await;
        let ctx = ReleaseCtx {
            targets: &self.targets,
            stats: &self.stats,
            key: &key,
            retries: &mut retries,
            now,
            stop: &self.stop,
        };
        release_confirmed(&self.store, ctx, confirmed).await
    }

    pub(super) async fn read(&self, key: &str) -> std::io::Result<Vec<u8>> {
        let (meta, body) = self.store.get_object("bkt", key).await.unwrap();
        let s = body.open(0, meta.size).await?;
        use futures_util::TryStreamExt;
        let chunks: Vec<_> = s.try_collect().await?;
        Ok(chunks.concat())
    }

    pub(super) async fn read_range(
        &self,
        key: &str,
        start: u64,
        len: u64,
    ) -> std::io::Result<Vec<u8>> {
        let (_, body) = self.store.get_object("bkt", key).await.unwrap();
        let s = body.open(start, len).await?;
        use futures_util::TryStreamExt;
        let chunks: Vec<_> = s.try_collect().await?;
        Ok(chunks.concat())
    }

    /// Every live remote copy, as (target index, provider key, version).
    pub(super) async fn live_copies(&self) -> Vec<(usize, String, String)> {
        let all = self.store.all_remote_ids().await.unwrap();
        let mut out = Vec::new();
        for r in all
            .into_iter()
            .filter(|r| r.state == jkbase_objectstore::RemoteState::Live)
        {
            for c in r.copies {
                let i = self.targets.rank(&c.target).unwrap();
                out.push((i, super::remote_key(&c.object_id).unwrap(), c.version_id));
            }
        }
        out
    }

    /// Provider versions held across every target.
    pub(super) fn provider_versions(&self) -> usize {
        self.s3.iter().map(|f| f.state().versions()).sum()
    }
}

/// Deterministic test bytes, long enough to span several sealed chunks and windows.
pub(super) fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
}
