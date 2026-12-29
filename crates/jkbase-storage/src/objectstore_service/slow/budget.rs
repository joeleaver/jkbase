//! The slow budget: per OWNER, not per project (design, "Metering, quota and money"). The cap is
//! the sum of `slow_storage_bytes_max` over the owner's live projects; it is checked against
//! every live slow byte of those projects (moved or still waiting for the mover) plus the owner's
//! 30-day early-delete tail, which outlives deleted projects. So a tenant can't fill a project,
//! delete it and start again for free: the tail stays, and the deleted project's grant goes.
//!
//! **A hard cap, not the storage quota's soft one.** The figures are exact (the engine's per-tier
//! totals are O(1) and kept in each manifest's transaction; the ledger is a control-store read),
//! so there is no TTL window to race. A slow write reserves its bytes under the owner's lock
//! before it starts and holds them until its response: a concurrent write of the same owner, in
//! any of its projects, sees them. Landed bytes count in the totals before the reservation
//! drops, so the overlap only ever over-counts.
//!
//! **An overwrite reserves its full length**, not its net change. A replaced slow object that
//! was moved retires into the early-delete tail and keeps counting for 30 days, so crediting it
//! would under-count; one still waiting for the mover could be credited, but only racily (a
//! concurrent delete of it between the check and the commit would leave both uncounted). So
//! the new object needs room before the old one goes: an over-count, never an under-count.
//!
//! Slow bytes still count toward the ordinary storage quota while they are on our disk (the
//! directory walk sees them, exactly as before); once moved they leave the directory and count
//! only here. The design's separate quota is for exactly that.

use jkbase_control::store::{LedgerOwner, QuotaLimits};
use jkbase_objectstore::{ObjectStore, TierUsage};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::SlowRefusal;
use crate::objectstore_service::ObjectStoreService;
use crate::objectstore_service::request::{is_valid_project_id, now_secs};
use axum::http::StatusCode;

/// Owner locks kept before idle ones are pruned.
const PRUNE_AT: usize = 1024;

/// Slow bytes a project may have waiting on local disk for the mover (landed but not moved,
/// plus writes in flight) before more are refused for now. Bounds what a provider outage, or
/// a mover that can't keep up, piles onto our disk. A write is never refused while nothing
/// waits, so an object larger than this still goes in, one at a time.
pub(in crate::objectstore_service) const WAITING_CAP: u64 = 32 << 30;

/// In-flight slow reservations and the per-owner lock that orders check-then-reserve.
/// Reservations are kept per owner (`t:`/`p:`) and per project (`w:`, for [`WAITING_CAP`]).
pub(in crate::objectstore_service) struct SlowBudgets {
    reserved: Arc<Mutex<HashMap<String, u64>>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    waiting_cap: std::sync::atomic::AtomicU64,
}

impl Default for SlowBudgets {
    fn default() -> Self {
        Self {
            reserved: Arc::default(),
            locks: Mutex::default(),
            waiting_cap: WAITING_CAP.into(),
        }
    }
}

/// Bytes a slow write holds against its owner until it is dropped (after the write's response,
/// when landed bytes are in the engine's totals).
pub(in crate::objectstore_service) struct SlowReservation {
    reserved: Arc<Mutex<HashMap<String, u64>>>,
    /// The owner's key and the project's.
    keys: [String; 2],
    bytes: u64,
}

impl Drop for SlowReservation {
    fn drop(&mut self) {
        let mut r = self.reserved.lock().unwrap_or_else(|p| p.into_inner());
        for key in &self.keys {
            if let Some(v) = r.get_mut(key) {
                *v = v.saturating_sub(self.bytes);
                if *v == 0 {
                    r.remove(key);
                }
            }
        }
    }
}

/// An owner's budget now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::objectstore_service) struct OwnerBudget {
    /// Live slow bytes across its projects plus its early-delete tail.
    pub in_force: u64,
    /// Sum of its live projects' `slow_storage_bytes_max`.
    pub cap: u64,
}

fn owner_key(owner: LedgerOwner<'_>) -> String {
    match owner {
        LedgerOwner::Tenant(t) => format!("t:{t}"),
        LedgerOwner::Project(p) => format!("p:{p}"),
    }
}

/// Live slow bytes of a project: moved plus still waiting for the mover.
pub(in crate::objectstore_service) fn live_slow_bytes(t: &TierUsage) -> u64 {
    t.slow_bytes.saturating_add(t.slow_pending_bytes)
}

impl ObjectStoreService {
    /// Reserve `bytes` of slow storage for a write into `project_id` (owned by `tenant`).
    ///
    /// Refusals (S3 has no slow-tier quota code, so the closest ones):
    /// - the project's own `slow_storage_bytes_max` is 0: `400 InvalidStorageClass` — the class
    ///   is not one this project may use (admin-granted, default off). Not retryable.
    /// - the owner's cap would be exceeded: `507 QuotaExceeded`, as the storage quota refuses.
    /// - the project already has [`WAITING_CAP`] bytes waiting for the mover (landed or in
    ///   flight): `503 SlowDown`, retryable once the mover catches up.
    /// - a figure can't be read: `503 SlowDown`, retryable.
    ///
    /// A slow write needs at least one byte of room, so a multipart initiate (which reserves
    /// nothing yet) is refused once the owner is at its cap.
    pub(in crate::objectstore_service) async fn reserve_slow(
        &self,
        project_id: &str,
        tenant: Option<&str>,
        bytes: u64,
        quota: &QuotaLimits,
    ) -> Result<SlowReservation, SlowRefusal> {
        if quota.slow_storage_bytes_max == 0 {
            return Err(SlowRefusal {
                status: StatusCode::BAD_REQUEST,
                code: "InvalidStorageClass",
                msg: "the slow tier (STANDARD_IA) is not enabled for this project".into(),
            });
        }
        let owner = LedgerOwner::of(tenant, project_id);
        let key = owner_key(owner);
        let lock = self.slow_budgets.owner_lock(&key);
        let _held = lock.lock().await;
        let budget = self.owner_budget(owner).await?;
        let reserved = self.slow_budgets.reserved_for(&key);
        let projected = budget
            .in_force
            .saturating_add(reserved)
            .saturating_add(bytes.max(1));
        if projected > budget.cap {
            return Err(SlowRefusal {
                status: StatusCode::INSUFFICIENT_STORAGE,
                code: "QuotaExceeded",
                msg: format!(
                    "slow storage quota exceeded: would hold {projected} bytes across the \
                     account's projects (deleted slow objects count until 30 days after their \
                     write), cap is {}",
                    budget.cap
                ),
            });
        }
        // Under the owner's lock, which every write into this project also takes.
        let wkey = format!("w:{project_id}");
        let waiting = self
            .project_tier_usage(project_id)
            .await?
            .slow_pending_bytes
            .saturating_add(self.slow_budgets.reserved_for(&wkey));
        if waiting > 0 && waiting.saturating_add(bytes.max(1)) > self.slow_budgets.waiting_cap() {
            return Err(SlowRefusal::unavailable(format!(
                "{waiting} bytes of this project's slow objects are still waiting to move off \
                 this server; try again later"
            )));
        }
        Ok(self.slow_budgets.reserve([key, wkey], bytes))
    }

    /// `owner`'s budget now. Every project is read through its write gate WITHOUT waiting
    /// ([`ProjectWriteGates::try_enter`](jkbase_control::project_gate::ProjectWriteGates::try_enter)):
    /// a caller already holds one gate, and one being drained is being deleted — its figures
    /// are about to move to the ledger, so the check is refused (retryable) rather than guessed.
    pub(in crate::objectstore_service) async fn owner_budget(
        &self,
        owner: LedgerOwner<'_>,
    ) -> Result<OwnerBudget, SlowRefusal> {
        let unavailable = |what: &str, e: &dyn std::fmt::Display| {
            tracing::warn!(error = %e, "slow budget: {what}");
            SlowRefusal::unavailable("the slow-tier budget can't be checked; try again later")
        };
        let projects = self
            .control
            .list_projects()
            .map_err(|e| unavailable("list projects", &e))?;
        let mut cap = 0u64;
        let mut live: HashMap<String, u64> = HashMap::new();
        for p in projects {
            let mine = match owner {
                LedgerOwner::Tenant(t) => p.tenant_id.as_deref() == Some(t),
                LedgerOwner::Project(id) => p.tenant_id.is_none() && p.id == id,
            };
            if !mine {
                continue;
            }
            let q = self
                .control
                .get_quota(&p.id)
                .map_err(|e| unavailable("quota", &e))?;
            cap = cap.saturating_add(q.slow_storage_bytes_max);
            let t = self.project_tier_usage(&p.id).await?;
            live.insert(p.id, live_slow_bytes(&t));
        }
        // A project registered since the listing has no figure: refuse, don't count it as 0.
        let in_force = self
            .control
            .tenant_slow_bytes_in_force(owner, now_secs(), |id| {
                live.get(id)
                    .copied()
                    .ok_or_else(|| anyhow::anyhow!("project {id} appeared mid-check"))
            })
            .map_err(|e| unavailable("in-force bytes", &e))?;
        Ok(OwnerBudget { in_force, cap })
    }

    /// A project's tier totals, read under its write gate without waiting (see
    /// [`owner_budget`](Self::owner_budget)). A project with no store root has none; the root is
    /// never created just to be read.
    pub(in crate::objectstore_service) async fn project_tier_usage(
        &self,
        project_id: &str,
    ) -> Result<TierUsage, SlowRefusal> {
        if !is_valid_project_id(project_id) {
            return Err(SlowRefusal::unavailable("invalid project id"));
        }
        let Some(_gate) = self.gates.try_enter(project_id) else {
            return Err(SlowRefusal::unavailable(
                "a project of this account is being deleted; try again shortly",
            ));
        };
        if !matches!(self.control.get_project(project_id), Ok(Some(_))) {
            return Ok(TierUsage::default());
        }
        let root = self.data_dir.join("objectstore").join(project_id);
        if !tokio::fs::try_exists(&root).await.unwrap_or(false) {
            return Ok(TierUsage::default());
        }
        let refused = |what: &str, e: &dyn std::fmt::Display| {
            tracing::warn!(project = %project_id, error = %e, "slow budget: {what}");
            SlowRefusal::unavailable("the slow-tier budget can't be checked; try again later")
        };
        // A cached store answers at once. Any other is opened for this read only, not cached:
        // one tenant's many projects must not evict every other tenant's open stores.
        if let Some(store) = self.cached_store(project_id) {
            return store
                .tier_usage()
                .await
                .map_err(|e| refused("tier usage", &e));
        }
        let opts = self.open_options(project_id);
        let store = tokio::task::spawn_blocking(move || ObjectStore::open_with(&root, opts))
            .await
            .map_err(|e| refused("open store", &e))?
            .map_err(|e| refused("open store", &e))?;
        let usage = store.tier_usage().await;
        // Closed (when no one else holds the root) before the gate is let go.
        let _ = tokio::task::spawn_blocking(move || drop(store)).await;
        usage.map_err(|e| refused("tier usage", &e))
    }
}

impl SlowBudgets {
    fn owner_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|p| p.into_inner());
        if locks.len() >= PRUNE_AT {
            locks.retain(|_, l| Arc::strong_count(l) > 1);
        }
        locks.entry(key.to_string()).or_default().clone()
    }

    fn reserved_for(&self, key: &str) -> u64 {
        let r = self.reserved.lock().unwrap_or_else(|p| p.into_inner());
        r.get(key).copied().unwrap_or(0)
    }

    fn reserve(&self, keys: [String; 2], bytes: u64) -> SlowReservation {
        let mut r = self.reserved.lock().unwrap_or_else(|p| p.into_inner());
        for key in &keys {
            let v = r.entry(key.clone()).or_default();
            *v = v.saturating_add(bytes);
        }
        SlowReservation {
            reserved: self.reserved.clone(),
            keys,
            bytes,
        }
    }

    fn waiting_cap(&self) -> u64 {
        self.waiting_cap.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(in crate::objectstore_service) fn set_waiting_cap(&self, cap: u64) {
        self.waiting_cap
            .store(cap, std::sync::atomic::Ordering::Relaxed);
    }
}
