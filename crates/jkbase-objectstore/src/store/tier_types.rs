//! The slow tier as the engine sees it: where a segment's remote copies live, what the
//! index counts per tier, and the seams the embedding server plugs into (a remote reader,
//! a notice of remote segments retired). The engine never talks to a provider itself:
//! targets and object ids are opaque strings the server's mover chose. See
//! `docs/cold-storage-tier-design.md`, "Customer objects: `SegmentStore`".

use crate::segments::ByteStream;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::Arc;

/// Where one segment's bytes live off-host: every copy, written before the manifest that
/// references them committed. Missing on a [`SegRef`](crate::SegRef) means local.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RemotePlacement {
    pub copies: Vec<RemoteCopy>,
    /// Unix secs the copies were written: the start of the provider's minimum-storage
    /// period, which an early delete is still billed for.
    pub written: u64,
}

/// One provider copy of a segment.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RemoteCopy {
    /// The copy's name in the server's config (e.g. `ovh-us-east`). Unique per segment.
    pub target: String,
    /// The object's name at that target (the per-copy encryption object id, hex).
    pub object_id: String,
    /// The provider's version of that object. Targets are versioned buckets, where only a
    /// delete naming the version removes the bytes (a plain delete just hides them). Empty
    /// in a pending row until the upload has minted it; a manifest always names one.
    pub version_id: String,
    /// Ciphertext bytes stored there; the segment's own size is the plaintext's.
    pub sealed_len: u64,
}

/// Running per-tier totals of the project's LIVE objects, kept in the index in the same
/// transaction as every manifest change (so never a directory walk, and never a LIST at a
/// provider). Remote bytes are plaintext sizes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TierUsage {
    /// Bytes of live objects' segments on local disk (every class).
    pub local_bytes: u64,
    /// Bytes of live objects' segments in the slow tier.
    pub slow_bytes: u64,
    /// Bytes of slow-class objects still on local disk: what the mover has yet to move.
    /// Part of `local_bytes`.
    pub slow_pending_bytes: u64,
    /// Live objects of the slow class, wherever their bytes are.
    pub slow_objects: u64,
    /// Slow-class objects with a segment still on local disk (the move queue's length).
    pub slow_pending_objects: u64,
}

/// A slow-class object whose bytes are still local, as queued for the mover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveJob {
    pub bucket: String,
    pub key: String,
    /// The object's local segments when it was queued, in object order. Bytes always
    /// land local and a swap replaces a whole manifest, so this is the whole manifest:
    /// pass its ids back to [`ObjectStore::swap_to_remote`](crate::ObjectStore::swap_to_remote)
    /// as the expected one.
    pub segments: Vec<crate::SegRef>,
}

/// How a [`swap_to_remote`](crate::ObjectStore::swap_to_remote) ended. A customer's
/// overwrite or delete racing the mover is normal, not an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapOutcome {
    /// The object now reads from the remote copies; its local segments await an index
    /// backup that includes the swap.
    Swapped,
    /// The object is gone or no longer has the expected manifest: nothing was swapped and
    /// the new remote copies were retired to remote garbage.
    Changed,
}

/// What [`restore_local`](crate::ObjectStore::restore_local) did about a lost remote copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// The object reads from its local segments again and is queued to move afresh; its
    /// remote segments became garbage.
    Restored,
    /// The object still reads from the remote segment, but its local segments were already
    /// freed. Only the remaining copies hold it: if none is left, the object is lost.
    LocalGone,
    /// No live object reads from that segment (overwritten, deleted, or never swapped).
    NotLive,
}

/// A remote segment to delete at every listed target: retired from a manifest, or
/// written by a mover that never committed it. Its row stays until each target confirms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteGarbage {
    pub id: String,
    /// Plaintext bytes.
    pub size: u64,
    /// Unix secs the copies were written (see [`RemotePlacement::written`]).
    pub written: u64,
    /// Unix secs it became unreachable. `retired - written` under the provider's minimum
    /// storage period is an early delete, billed as if kept.
    pub retired: u64,
    /// Written by a move that never swapped in: it failed, timed out, was abandoned by a
    /// dead mover, or lost to the customer's own overwrite (`SwapOutcome::Changed`). No
    /// object ever read from these copies and the object never left local disk, so they are
    /// deleted like any garbage but never charged to anyone's early-delete ledger: the
    /// provider's minimum-storage fee for them is the host's cost of moving, not the tenant's.
    pub never_live: bool,
    /// The copies not yet confirmed deleted.
    pub copies: Vec<RemoteCopy>,
}

/// Why a remote segment is still held — see [`ObjectStore::all_remote_ids`](crate::ObjectStore::all_remote_ids).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteState {
    /// Referenced by a live object's manifest.
    Live,
    /// Written (or being written) by the mover, not yet committed.
    Pending,
    /// Unreachable, awaiting deletion at its targets.
    Garbage,
}

/// One remote segment the project holds, for the project-delete handover: the server
/// moves every one of these to a deletion queue that outlives the project's directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteRecord {
    pub id: String,
    pub size: u64,
    pub written: u64,
    pub state: RemoteState,
    /// Garbage (or pending) no object ever read from: see [`RemoteGarbage::never_live`].
    pub never_live: bool,
    /// The copies still to delete (for garbage, those not yet confirmed).
    pub copies: Vec<RemoteCopy>,
}

/// Reads a remote segment's plaintext. The server implements it (fetch, decrypt, verify,
/// fail over to the next copy); the engine only routes a remote [`SegRef`](crate::SegRef)
/// to it. Like [`SegmentStore::read`](crate::segments::SegmentStore::read), it must error
/// rather than return fewer than `len` bytes: the client was promised a length.
#[async_trait]
pub trait RemoteReader: Send + Sync {
    async fn read(
        &self,
        id: &str,
        placement: &RemotePlacement,
        offset: u64,
        len: u64,
    ) -> io::Result<ByteStream>;
}

/// Called after a commit that made remote segments unreachable (a delete, an overwrite)
/// with what it retired, so the server can record early deletes promptly. A notice, not
/// the record: the same facts sit durably in remote garbage until every copy is
/// confirmed deleted, and [`claim_remote_due`](crate::ObjectStore::claim_remote_due)
/// returns them, so a ledger keyed by segment id stays exact across a crash.
pub type RemoteRetiredHook = Arc<dyn Fn(&[RemoteGarbage]) + Send + Sync>;

/// Called on the committing thread with the bucket and key, around a commit that may change or remove
/// what is read there: for copies kept elsewhere, which have to go.
pub type ObjectChangedHook = Arc<dyn Fn(ObjectChange, &str, &str) -> io::Result<()> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectChange {
    /// An error stops the change. The commit may still fail after this.
    Coming,
    /// Committed, and the caller isn't told yet. An error fails the request, though the change
    /// stands: its client then asks again. So a delete of what isn't there comes here too, as an
    /// earlier one may have got no further.
    Made,
}

/// What the embedding server plugs into a store. One store per root per process, so
/// options given to any open apply to every handle on that root; `None` leaves what an
/// earlier open installed.
#[derive(Clone, Default)]
pub struct OpenOptions {
    /// Without one, reading an object whose bytes are remote fails with
    /// [`ObjectError::SlowTierUnavailable`](crate::ObjectError::SlowTierUnavailable).
    pub remote_reader: Option<Arc<dyn RemoteReader>>,
    pub on_remote_retired: Option<RemoteRetiredHook>,
    pub on_object_changed: Option<ObjectChangedHook>,
}
