//! The slow tier's remote side, as the service holds it: the configured targets, the host's
//! backup keys, one remote reader per project, and the store accessor the background passes
//! (`slow_remote::runner`) use.
//!
//! **Off unless configured.** Without a `--slow-tier-config` there is no [`SlowTier`]: no
//! reader is installed, so a remote object can't exist to be read, nothing moves and slow
//! uploads stay on local disk. Without backup keys (no `--backup-config`) the tier is
//! configured but inert: nothing can be sealed (no recovery recipient) or opened (no host
//! key), so the reader is absent too, and the mover logs once that it waits for them.
//!
//! **One reader per project.** Each open of a root installs its options (the engine keeps the
//! latest), and the sweep and the passes open roots too: they all get the SAME reader, so a
//! project's share of provider requests ([`GETS_PER_PROJECT`]) is one share, not one per open.
//!
//! [`GETS_PER_PROJECT`]: crate::slow_remote::reader::GETS_PER_PROJECT

use anyhow::Result;
use async_trait::async_trait;
use jkbase_control::api::{LoopStatus, SlowTierLoops, SlowTierStats};
use jkbase_control::backup_keys::BackupKeys;
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::Store;
use jkbase_objectstore::{ObjectStore, RemoteReader};
use std::path::PathBuf;
use std::sync::Arc;

use super::read_meter::ProjectReadMeter;
use crate::boot::supervise::LoopHealth;
use crate::objectstore_service::ObjectStoreService;
use crate::objectstore_service::request::is_valid_project_id;
use crate::slow_remote::config::SlowTargets;
use crate::slow_remote::provider_check::ProjectStores;
use crate::slow_remote::reader::RemoteSegments;
use crate::slow_remote::stats::SlowStats;

/// The configured slow tier.
pub(crate) struct SlowTier {
    pub(crate) targets: Arc<SlowTargets>,
    /// `None`: no backup config, so nothing is sealed or read remotely.
    pub(crate) keys: Option<Arc<BackupKeys>>,
    pub(crate) stats: Arc<SlowStats>,
}

impl SlowTier {
    /// The operator's counters (`GET /slow-tier/stats`).
    pub(crate) fn report(&self) -> SlowTierStats {
        let s = &*self.stats;
        let get = SlowStats::get;
        SlowTierStats {
            targets: self.targets.targets().len() as u64,
            keys: self.keys.is_some(),
            moved_objects: get(&s.moved_objects),
            moved_bytes: get(&s.moved_bytes),
            move_failures: get(&s.move_failures),
            fetched_bytes: get(&s.fetched_bytes),
            verified_bytes: get(&s.verified_bytes),
            read_failures: get(&s.read_failures),
            read_failovers: get(&s.read_failovers),
            copies_deleted: get(&s.copies_deleted),
            delete_failures: get(&s.delete_failures),
            provider_missing: get(&s.provider_missing),
            provider_orphans: get(&s.provider_orphans),
            release_stuck: get(&s.release_stuck),
            loops: SlowTierLoops {
                mover: status(&s.loops.mover),
                release: status(&s.loops.release),
                drain: status(&s.loops.drain),
                check: status(&s.loops.check),
            },
        }
    }
}

fn status(h: &LoopHealth) -> LoopStatus {
    LoopStatus {
        alive: h.alive(),
        restarts: h.restarts(),
    }
}

impl ObjectStoreService {
    /// Turn the remote side on (`None`: off; see the module docs). Before any store is opened.
    pub(crate) fn with_slow_tier(mut self, tier: Option<SlowTier>) -> Self {
        self.slow_tier = tier;
        self
    }

    pub(crate) fn slow_tier(&self) -> Option<&SlowTier> {
        self.slow_tier.as_ref()
    }

    pub(crate) fn control(&self) -> &Store {
        &self.control
    }

    pub(crate) fn gates(&self) -> &Arc<ProjectWriteGates> {
        &self.gates
    }

    /// `{data_dir}/objectstore`: every root, and the index-restore marker.
    pub(crate) fn objectstore_dir(&self) -> PathBuf {
        self.data_dir.join("objectstore")
    }

    /// `project_id`'s remote reader, made once (see the module docs); `None` while the tier is
    /// off or has no keys.
    pub(in crate::objectstore_service) fn remote_reader(
        &self,
        project_id: &str,
    ) -> Option<Arc<dyn RemoteReader>> {
        let tier = self.slow_tier.as_ref()?;
        let keys = tier.keys.as_ref()?;
        let mut readers = self.readers.lock().unwrap_or_else(|p| p.into_inner());
        let reader = readers.entry(project_id.to_string()).or_insert_with(|| {
            let meter = Arc::new(ProjectReadMeter {
                project_id: project_id.to_string(),
                months: self.slow_months.clone(),
            });
            Arc::new(RemoteSegments::new(
                project_id.to_string(),
                self.control.clone(),
                keys.clone(),
                tier.targets.clone(),
                tier.stats.clone(),
                Some(meter),
            ))
        });
        Some(reader.clone() as Arc<dyn RemoteReader>)
    }

    /// `project_id`'s store for a background pass, if the project is registered and its root
    /// exists; never creates one. The caller holds the project's write gate (P0-DEL-1), so the
    /// root can't be removed between the check and the open, and hands the store to
    /// [`close_store`](Self::close_store) before letting the gate go. A cached store is used
    /// as is; any other is opened for the pass only, not cached: passes over every project
    /// must not evict the stores tenants are using.
    pub(crate) async fn pass_store(&self, project_id: &str) -> Result<Option<Arc<ObjectStore>>> {
        if !self.root_in_use(project_id).await? {
            return Ok(None);
        }
        if let Some(store) = self.cached_store(project_id) {
            return Ok(Some(store));
        }
        let root = self.objectstore_dir().join(project_id);
        let opts = self.open_options(project_id);
        let store =
            tokio::task::spawn_blocking(move || ObjectStore::open_with(&root, opts)).await??;
        Ok(Some(Arc::new(store)))
    }

    /// Let go of a [`pass_store`](Self::pass_store) store: on the blocking pool, as closing the
    /// last handle on an index flushes and fsyncs.
    pub(crate) async fn close_store(&self, store: Arc<ObjectStore>) {
        let _ = tokio::task::spawn_blocking(move || drop(store)).await;
    }

    /// Bytes of `project_id`'s local segments that moves displaced and that still await
    /// release (0 without a root).
    pub(in crate::objectstore_service) async fn awaiting_release_bytes(
        &self,
        project_id: &str,
    ) -> std::result::Result<u64, String> {
        let Some(_gate) = self.gates.try_enter(project_id) else {
            return Err("the project is being deleted".into());
        };
        let store = match self.pass_store(project_id).await {
            Ok(Some(s)) => s,
            Ok(None) => return Ok(0),
            Err(e) => return Err(e.to_string()),
        };
        let awaiting = store.awaiting_release().await;
        self.close_store(store).await;
        awaiting.map(|(_, bytes)| bytes).map_err(|e| e.to_string())
    }

    /// The project is registered and its root exists.
    pub(crate) async fn root_in_use(&self, project_id: &str) -> Result<bool> {
        if !is_valid_project_id(project_id) || self.control.get_project(project_id)?.is_none() {
            return Ok(false);
        }
        Ok(tokio::fs::try_exists(self.objectstore_dir().join(project_id)).await?)
    }
}

/// The provider check's view of every store: the service's cached entries. A project being
/// deleted is waited out (its copies are in the delete queue by then, or it was not deleted
/// after all and its store is read): never skipped, which would make its copies look unknown.
#[async_trait]
impl ProjectStores for ObjectStoreService {
    async fn open(&self, project_id: &str) -> Result<Option<Arc<ObjectStore>>> {
        let _gate = self.gates.enter(project_id).await;
        if !self.root_in_use(project_id).await? {
            return Ok(None);
        }
        Ok(Some(self.project_entry(project_id).await?.store.clone()))
    }
}
