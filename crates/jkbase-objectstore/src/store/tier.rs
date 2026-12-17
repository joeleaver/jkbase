//! The slow tier's engine API for the embedding server: totals for quota and billing, the
//! move queue and swap for the mover, remote garbage for the remote sweeper, and the
//! project-delete handover. The engine stores no remote byte itself; see `index::mover`
//! for why each step is crash- and race-safe.

use super::*;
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
    /// Must return before the first byte reaches any target.
    pub async fn add_remote_pending(
        &self,
        id: &str,
        size: u64,
        copies: &[RemoteCopy],
    ) -> Result<()> {
        let (id, copies) = (id.to_string(), copies.to_vec());
        self.inner
            .ixw(move |ix| ix.add_remote_pending(&id, size, &copies, now_secs()))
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

    /// An index backup taken at `backup_taken_at` (unix secs) is off-host: the local
    /// segments moves displaced before then are freed (unless a GET still reads them, in
    /// which case the sweeper frees them later). Returns how many were deleted now.
    pub async fn release_local_after(&self, backup_taken_at: u64) -> Result<usize> {
        let mut n = 0;
        loop {
            let retired = self
                .inner
                .ixw(move |ix| ix.release_local_after(backup_taken_at, now_secs()))
                .await?;
            let more = retired.len() == crate::index::RELEASE_BATCH;
            n += self.inner.reclaim(retired).await?;
            if !more {
                return Ok(n);
            }
        }
    }

    /// Up to `limit` remote segments to delete at their listed targets (stale remote
    /// pending first becomes garbage). A segment a GET in this process is still streaming
    /// is held back until a later call.
    pub async fn claim_remote_due(&self, limit: usize) -> Result<Vec<RemoteGarbage>> {
        let due = self
            .inner
            .ixw(move |ix| ix.claim_remote_due(now_secs(), limit))
            .await?;
        Ok(due
            .into_iter()
            .filter(|g| !self.inner.pins.is_pinned(&g.id))
            .collect())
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
}
