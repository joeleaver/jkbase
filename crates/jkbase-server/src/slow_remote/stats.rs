//! Running counters of the slow tier's remote side, for the operator and the daily comparison
//! with the providers' own usage figures (design, "Metering, quota and money"). Process-lifetime
//! totals, shown to the operator at `GET /slow-tier/stats` (`objectstore_service::slow::tier`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::boot::supervise::LoopHealth;

#[derive(Default, Debug)]
pub(crate) struct SlowStats {
    /// Objects swapped onto their remote copies, and their plaintext bytes.
    pub(crate) moved_objects: AtomicU64,
    pub(crate) moved_bytes: AtomicU64,
    /// Moves given up (a failed copy, a refused swap, a timeout). Their copies became garbage.
    pub(crate) move_failures: AtomicU64,
    /// Moves that lost to a customer's overwrite or delete (normal, not a failure).
    pub(crate) moves_changed: AtomicU64,
    /// Sealed bytes fetched from providers by reads: what the providers bill.
    pub(crate) fetched_bytes: AtomicU64,
    /// Sealed bytes read back to verify copies before their local segments are freed (billed
    /// as retrieval too, to the host: `release`).
    pub(crate) verified_bytes: AtomicU64,
    /// Reads no copy could serve (the client got a 500, or a body cut short). Loud: with one
    /// copy, an object may be lost.
    pub(crate) read_failures: AtomicU64,
    /// Reads that had to use a copy after the first one tried.
    pub(crate) read_failovers: AtomicU64,
    /// Copies deleted at a target (every version gone), and deletes that failed.
    pub(crate) copies_deleted: AtomicU64,
    pub(crate) delete_failures: AtomicU64,
    /// Provider check: copies the index names that a target lacks (loud: data may be lost),
    /// and objects no index names that were queued for deletion.
    pub(crate) provider_missing: AtomicU64,
    pub(crate) provider_orphans: AtomicU64,
    /// Swaps given up after repeated failed checks before release (`release`): their objects
    /// stay local until a restart retries them. Loud: a provider keeps failing one object.
    pub(crate) release_stuck: AtomicU64,
    /// The passes' supervisors' view of them (`runner`): running, and restarts after a panic
    /// or an early return.
    pub(crate) loops: SlowLoops,
}

/// Each pass's [`LoopHealth`].
#[derive(Default, Debug)]
pub(crate) struct SlowLoops {
    pub(crate) mover: Arc<LoopHealth>,
    pub(crate) release: Arc<LoopHealth>,
    pub(crate) drain: Arc<LoopHealth>,
    pub(crate) check: Arc<LoopHealth>,
}

impl SlowStats {
    pub(crate) fn add(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }
}
