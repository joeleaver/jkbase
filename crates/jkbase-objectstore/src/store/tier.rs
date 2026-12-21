//! The slow tier's engine API for the embedding server: totals for quota and billing, the
//! move queue and swap for the mover, remote garbage for the remote sweeper, and the
//! project-delete handover. The engine stores no remote byte itself; see `index::mover`
//! for why each step is crash- and race-safe.

use super::*;
use crate::index::ReleaseCandidate;
use crate::segments::ByteStream;
use futures_util::StreamExt;

impl ObjectStore {
    /// Per-tier totals of the live objects — O(1), kept in step with every manifest.
    pub async fn tier_usage(&self) -> Result<TierUsage> {
        self.inner.ix(|ix| ix.tier_usage()).await
    }

    /// Up to `limit` slow-class objects whose bytes are still local, in `(bucket, key)`
    /// order after `start_after`.
    pub async fn next_to_move(
        &self,
        start_after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<MoveJob>> {
        let after = start_after.map(|(b, k)| (b.to_string(), k.to_string()));
        self.inner
            .ix(move |ix| {
                ix.next_to_move(after.as_ref().map(|(b, k)| (b.as_str(), k.as_str())), limit)
            })
            .await
    }

    /// Stream a queued local segment's bytes for the mover. The segment is pinned while
    /// the stream lives, so a customer's overwrite meanwhile can't delete it mid-copy; if
    /// the overwrite reclaimed it before the pin, the read fails and the swap would have
    /// been refused anyway.
    pub async fn move_source(&self, seg: &SegRef) -> Result<ByteStream> {
        if seg.remote.is_some() {
            return Err(ObjectError::InvalidArgument(format!(
                "segment {} is already remote",
                seg.id
            )));
        }
        let pin = PinGuard::new(&self.inner, std::slice::from_ref(seg));
        let s = self.inner.segments.read(&seg.id, 0, seg.size).await?;
        Ok(Box::pin(s.map(move |chunk| {
            let _ = &pin;
            chunk
        })))
    }

    /// Record remote segment `id` (from [`new_segment_id`]) as being written to `copies`.
    /// Must return before the first byte reaches any target, so the copies' versions may
    /// be empty until [`record_remote_versions`](Self::record_remote_versions). The caller
    /// must bound the copy well under [`PENDING_ORPHAN_AGE`](crate::index::PENDING_ORPHAN_AGE): past it
    /// the remote sweep treats the row as a dead mover's and deletes the copies. An id
    /// already naming any segment, local or remote, is refused.
    pub async fn add_remote_pending(
        &self,
        id: &str,
        size: u64,
        copies: &[RemoteCopy],
    ) -> Result<()> {
        // A live local segment is in no index table but its manifest; its bytes name it.
        if self.inner.segments.contains(id).await? {
            return Err(ObjectError::InvalidArgument(format!(
                "segment id {id} is already in use"
            )));
        }
        let (id, copies) = (id.to_string(), copies.to_vec());
        self.inner
            .ixw(move |ix| ix.add_remote_pending(&id, size, &copies, now_secs()))
            .await
    }

    /// The uploads of remote pending `id` are done: record the version each target
    /// returned (`copies` = the pending copies, same order, versions filled in). Returns
    /// false if `id` is no longer pending (the sweep took it): give up the move.
    pub async fn record_remote_versions(&self, id: &str, copies: &[RemoteCopy]) -> Result<bool> {
        let (id, copies) = (id.to_string(), copies.to_vec());
        self.inner
            .ixw(move |ix| ix.record_remote_versions(&id, &copies))
            .await
    }

    /// Give up on remote pending `id`: its copies become remote garbage. Returns whether
    /// it was still pending.
    pub async fn discard_remote_pending(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.inner
            .ixw(move |ix| ix.discard_remote_pending(&id, now_secs()))
            .await
    }

    /// Point `bucket/key` at `new_refs` iff its manifest is still `expected` — see
    /// [`SwapOutcome`]. The local segments it replaces stay on disk (and readable by any
    /// GET already streaming them) until [`release_local_after`](Self::release_local_after).
    pub async fn swap_to_remote(
        &self,
        bucket: &str,
        key: &str,
        expected: &[String],
        new_refs: &[SegRef],
    ) -> Result<SwapOutcome> {
        let (b, k) = (bucket.to_string(), key.to_string());
        let (expected, refs) = (expected.to_vec(), new_refs.to_vec());
        self.inner
            .ixw(move |ix| ix.swap_to_remote(&b, &k, &expected, &refs, now_secs()))
            .await
    }

    /// The index's swap sequence number. An index backup reads it before (or with) its
    /// snapshot and, once the snapshot is off-host, passes it to
    /// [`release_local_after`](Self::release_local_after).
    pub async fn index_seq(&self) -> Result<u64> {
        self.inner.ix(|ix| ix.index_seq()).await
    }

    /// Write a consistent copy of the index to `dst` (which must not exist) and return
    /// the [`index_seq`](Self::index_seq) it contains: the backup ships the file, then
    /// passes that number to [`release_local_after`](Self::release_local_after). Copied
    /// inside one read transaction, so reads and writes carry on meanwhile; see
    /// `index::snapshot`. The copy opens as the index of a root with [`open`](Self::open).
    /// The read transaction pins the pages of the state it reads for as long as the copy
    /// runs, so the index file can grow by what is written meanwhile until it ends.
    pub async fn snapshot_index(&self, dst: &Path) -> Result<u64> {
        let dst = dst.to_path_buf();
        self.inner.ix(move |ix| ix.snapshot_to(&dst)).await
    }

    /// After restoring the index from a backup, raise its swap sequence number past `n`,
    /// the highest one used before the restore, so no later swap reuses a number a
    /// pre-restore release already covers (which would free that swap's local copy
    /// before any backup names its remote one).
    pub async fn bump_seq_past(&self, n: u64) -> Result<()> {
        self.inner.ixw(move |ix| ix.bump_seq_past(n)).await
    }

    /// An index backup whose snapshot followed [`index_seq`](Self::index_seq) =
    /// `backup_seq` is off-host: the local segments displaced by swaps numbered at or
    /// below it are freed (unless a GET still reads them, in which case the sweeper frees
    /// them later). A sequence number, not a time: no clock step can free a segment a
    /// backup still needs. Returns how many were deleted now.
    pub async fn release_local_after(&self, backup_seq: u64) -> Result<usize> {
        let mut n = 0;
        loop {
            let retired = self
                .inner
                .ixw(move |ix| ix.release_local_after(backup_seq, now_secs()))
                .await?;
            let more = retired.len() == crate::index::RELEASE_BATCH;
            n += self.inner.reclaim(retired).await?;
            if !more {
                return Ok(n);
            }
        }
    }

    /// Up to `limit` swaps numbered at or below `backup_seq` (an off-host index backup's)
    /// whose local segments still await release, with the remote segments to check first.
    /// See `index::release`.
    pub async fn release_candidates(
        &self,
        backup_seq: u64,
        limit: usize,
    ) -> Result<Vec<ReleaseCandidate>> {
        self.inner
            .ix(move |ix| ix.release_candidates(backup_seq, limit))
            .await
    }

    /// Local segments displaced by swaps and not yet released, as (segments, bytes): disk
    /// this project still holds for objects that now read from their remote copies. Walks
    /// the awaiting table, so for an operator's display, not a hot path.
    pub async fn awaiting_release(&self) -> Result<(u64, u64)> {
        self.inner.ix(|ix| ix.awaiting_release()).await
    }

    /// Free the local segments of swaps `seqs` (from
    /// [`release_candidates`](Self::release_candidates)), whose remote copies the caller has
    /// just checked. Returns how many segments were deleted now.
    pub async fn release_swaps(&self, seqs: &[u64], backup_seq: u64) -> Result<usize> {
        let seqs = seqs.to_vec();
        let retired = self
            .inner
            .ixw(move |ix| ix.release_swaps(&seqs, backup_seq, now_secs()))
            .await?;
        self.inner.reclaim(retired).await
    }

    /// A copy of remote segment `remote_id` is lost: put its object back on the local
    /// segments the swap displaced, if they are still here, and queue it to move again.
    pub async fn restore_local(&self, remote_id: &str) -> Result<RestoreOutcome> {
        let id = remote_id.to_string();
        let (outcome, retired) = self
            .inner
            .ixw(move |ix| ix.restore_local(&id, now_secs()))
            .await?;
        self.inner.reclaim(retired).await?;
        Ok(outcome)
    }

    /// Up to `limit` remote segments to delete at their listed targets (stale remote
    /// pending first becomes garbage). A segment a GET in this process is still streaming
    /// is held back until a later call, without taking a place in `limit`.
    pub async fn claim_remote_due(&self, limit: usize) -> Result<Vec<RemoteGarbage>> {
        let inner = self.inner.clone();
        self.inner
            .ixw(move |ix| ix.claim_remote_due(now_secs(), limit, &|id| inner.pins.is_pinned(id)))
            .await
    }

    /// `target` deleted its copy of `id`; the row goes once every copy has. Returns
    /// whether it is gone.
    pub async fn confirm_remote_deleted(&self, id: &str, target: &str) -> Result<bool> {
        let (id, target) = (id.to_string(), target.to_string());
        self.inner
            .ixw(move |ix| ix.confirm_remote_deleted(&id, &target))
            .await
    }

    /// Every remote segment the project holds (live, pending, garbage), for the
    /// project-delete path to hand to a queue that outlives the project's directory. The
    /// server stops the project's mover first, or a swap could land after the listing.
    pub async fn all_remote_ids(&self) -> Result<Vec<RemoteRecord>> {
        self.inner.ix(|ix| ix.all_remote_ids()).await
    }

    /// The remote segments with a copy whose object id starts with `prefix`, each with only
    /// those copies: one slice of [`all_remote_ids`](Self::all_remote_ids), for a walk that
    /// must not hold a large index at once (the server's provider check).
    pub async fn remote_ids_with_prefix(&self, prefix: &str) -> Result<Vec<RemoteRecord>> {
        let prefix = prefix.to_string();
        self.inner
            .ix(move |ix| ix.remote_ids_with_prefix(&prefix))
            .await
    }
}
