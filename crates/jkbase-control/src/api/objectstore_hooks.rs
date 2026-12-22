//! The object-store service's side of the control plane. The control plane never opens a
//! tenant's store (it must not depend on the object store for its own state), so what needs one
//! goes through [`ObjectStoreHooks`], which the server provides.

use super::*;
use jkbase_common::backup::{FilesWaiting, WaitingFilesPage};

/// A boxed future borrowing its hook, as the other server-provided callbacks return.
pub type HookFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the object-store service does for project delete and for the usage / quota APIs.
pub trait ObjectStoreHooks: Send + Sync {
    /// Drop `project_id`'s cached store (its open index). Delete calls this holding the drained
    /// write gate, before the root goes, so no later request reuses the deleted incarnation.
    fn evict(&self, project_id: &str);

    /// Hand every remote (slow-tier) segment the project's store holds — live, pending and
    /// garbage — to the remote-delete queue and charge the early deletes to `tenant_id` (the
    /// owner at delete; `None` = the project is its own owner), THEN remove the root. On any
    /// failure the root is KEPT and the error returned: the index is the only list of those
    /// segments, and one dropped is paid for forever.
    ///
    /// Call only holding the project's DRAINED write gate. That drain is what stops the
    /// project's slow-tier mover: it enters the same gate for every pass, as the sweeper does,
    /// so no swap can land after the listing.
    fn release_root<'a>(
        &'a self,
        project_id: &'a str,
        tenant_id: Option<&'a str>,
    ) -> HookFuture<'a, std::result::Result<(), String>>;

    /// The project's slow-tier figures for the usage and quota APIs.
    fn slow_usage<'a>(
        &'a self,
        project_id: &'a str,
    ) -> HookFuture<'a, std::result::Result<SlowUsage, String>>;

    /// How the project's files stand off this server; `None` where backups are off. Of constant
    /// cost, but it may open the project's index.
    fn backup_files<'a>(
        &'a self,
        _project_id: &'a str,
    ) -> HookFuture<'a, std::result::Result<Option<FilesBackup>, String>> {
        Box::pin(async { Ok(None) })
    }

    /// Up to `limit` of them after `cursor`, the page before's `next`.
    fn backup_waiting<'a>(
        &'a self,
        _project_id: &'a str,
        _cursor: Option<&'a str>,
        _limit: usize,
    ) -> HookFuture<'a, std::result::Result<WaitingFilesPage, WaitingRefused>> {
        Box::pin(async { Ok(WaitingFilesPage::default()) })
    }

    /// The host's slow-tier counters for the operator (`GET /slow-tier/stats`); `None` while
    /// the tier's remote side is off.
    fn slow_tier_stats(&self) -> Option<SlowTierStats> {
        None
    }
}

/// What the object-store service knows of a project's backed-up files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilesBackup {
    /// `copy` says only whether the last copy sent holds every change: whether that copy is any
    /// good is the catalogue's to say.
    pub files: FilesWaiting,
    /// Sealed bytes of the version the owner's limit refused when it last stopped the sender,
    /// if that is why files wait. It may fit by now.
    pub refused_bytes: Option<u64>,
}

/// Why a page of waiting files wasn't given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitingRefused {
    /// The cursor is no page's `next`.
    BadCursor,
    Failed(String),
}

/// The slow tier's remote side on this host since the server started (process-lifetime
/// counters; the loud ones are logged at `error` as they happen).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowTierStats {
    /// Provider copies configured.
    pub targets: u64,
    /// Whether the backup keys are present: without them nothing moves or reads remotely.
    pub keys: bool,
    pub moved_objects: u64,
    pub moved_bytes: u64,
    pub move_failures: u64,
    /// Sealed bytes fetched by reads, and read back to verify copies before release.
    pub fetched_bytes: u64,
    pub verified_bytes: u64,
    /// Reads no copy could serve (with one copy, an object may be lost).
    pub read_failures: u64,
    pub read_failovers: u64,
    pub copies_deleted: u64,
    pub delete_failures: u64,
    /// Provider check: live copies a target lacks, and unknown objects queued for deletion.
    pub provider_missing: u64,
    pub provider_orphans: u64,
    /// Swaps whose release checks were given up after repeated provider errors.
    pub release_stuck: u64,
    /// The background passes: a pass not running while the tier is on (the mover and the
    /// release need the backup keys), or restarted often, is worth a look.
    pub loops: SlowTierLoops,
}

/// Each slow-tier pass's [`LoopStatus`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowTierLoops {
    pub mover: LoopStatus,
    pub release: LoopStatus,
    pub drain: LoopStatus,
    pub check: LoopStatus,
}

/// A supervised background loop: running now, and restarts after a panic or an early return
/// since the server started (each logged at `error`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopStatus {
    pub alive: bool,
    pub restarts: u64,
}

/// A project's slow-tier figures, and its owner's budget (the slow cap is per tenant: the sum of
/// its live projects' `slow_storage_bytes_max`, against every live slow byte of those projects
/// plus the 30-day early-delete tail, deleted projects' included).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowUsage {
    /// Live objects' bytes on this host's disk, every class (slow ones not yet moved included).
    pub local_bytes: u64,
    /// Live slow objects' bytes in the slow tier.
    pub moved_bytes: u64,
    /// Live slow objects' bytes still on local disk, waiting for the mover (part of
    /// `local_bytes`). They count toward BOTH the storage quota (they are on our disk) and the
    /// slow budget (they are bound there).
    pub pending_bytes: u64,
    /// Live slow objects.
    pub objects: u64,
    /// Of `objects`, those still on local disk waiting for the mover.
    #[serde(default)]
    pub pending_objects: u64,
    /// Bytes of local segments that moves displaced, still on this host's disk until an
    /// off-host backup names the move and every copy has read back whole (in no live total).
    #[serde(default)]
    pub awaiting_release_bytes: u64,
    /// The owner's slow bytes in force now: every live slow byte across its projects plus its
    /// early-delete tail. What a slow upload is refused against.
    pub owner_in_force_bytes: u64,
    /// The owner's slow cap: the sum of its live projects' `slow_storage_bytes_max`.
    pub owner_cap_bytes: u64,
}
