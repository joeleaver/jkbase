//! The object-store service's side of the control plane. The control plane never opens a
//! tenant's store (it must not depend on the object store for its own state), so what needs one
//! goes through [`ObjectStoreHooks`], which the server provides.

use super::*;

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
    /// The owner's slow bytes in force now: every live slow byte across its projects plus its
    /// early-delete tail. What a slow upload is refused against.
    pub owner_in_force_bytes: u64,
    /// The owner's slow cap: the sum of its live projects' `slow_storage_bytes_max`.
    pub owner_cap_bytes: u64,
}
