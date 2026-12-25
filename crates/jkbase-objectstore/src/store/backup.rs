//! The off-host backup's engine API for the embedding server's sender and ledger: the
//! queue of versions to send, the journal of each upload, naming a sent version, and the
//! outbox of files no index copy names any more. Each call is one index transaction; see
//! `index::backup_send` for why a crash between any two is safe.

use super::*;
use crate::segments::ByteStream;
use futures_util::StreamExt;
use jkbase_pace::ReadLimit;
use md5::{Digest, Md5};
use std::collections::HashSet;
use tokio::sync::oneshot;

impl ObjectStore {
    /// Up to `limit` versions waiting to go off-host, oldest change first.
    pub async fn next_backup_batch(&self, limit: usize) -> Result<Vec<BackupJob>> {
        self.next_backup_batch_except(limit, |_| false).await
    }

    /// As [`Self::next_backup_batch`], but for files marked unreadable at a time `held` says so
    /// of.
    pub async fn next_backup_batch_except(
        &self,
        limit: usize,
        held: impl Fn(u64) -> bool + Send + 'static,
    ) -> Result<Vec<BackupJob>> {
        self.inner
            .ix(move |ix| ix.next_backup_batch(limit, held))
            .await
    }

    /// The bytes of `job` couldn't be read here at `at` (unix secs), or could after all (`None`).
    /// It goes on waiting; the mark outlives a restart and ends with any change to the file.
    /// Returns whether `job` is still live and waiting: else nothing is marked, and a segment not
    /// found is one the tenant's change reclaimed.
    pub async fn note_unreadable(&self, job: &BackupJob, at: Option<u64>) -> Result<bool> {
        let job = job.clone();
        self.inner
            .ixw(move |ix| ix.note_unreadable(&job, at, false))
            .await
    }

    /// As [`Self::note_unreadable`]: the bytes of `job` could be read here at `at`, but aren't
    /// those it was stored with.
    pub async fn note_altered(&self, job: &BackupJob, at: u64) -> Result<bool> {
        let job = job.clone();
        self.inner
            .ixw(move |ix| ix.note_unreadable(&job, Some(at), true))
            .await
    }

    /// When the `n`-th longest untried of the files marked unreadable was last tried (the last,
    /// if there are fewer), a time after `now` being 0; `None` if there are none.
    pub async fn unreadable_tried(&self, n: usize, now: u64) -> Result<Option<u64>> {
        self.inner.ix(move |ix| ix.unreadable_tried(n, now)).await
    }

    /// Stream a local segment's bytes for a sender (the backup's or the mover). The segment
    /// is pinned while the stream lives, so a customer's overwrite or delete meanwhile
    /// can't delete it mid-copy; one already reclaimed fails the read (`NotFound`), and the
    /// version it belonged to can no longer be named anyway.
    pub async fn local_source(&self, seg: &SegRef) -> Result<ByteStream> {
        if seg.remote.is_some() {
            return Err(ObjectError::InvalidArgument(format!(
                "segment {} is remote",
                seg.id
            )));
        }
        let pin = PinGuard::new(&self.inner, std::slice::from_ref(seg));
        let s = self.inner.segments.read(&seg.id, 0, seg.size).await?;
        #[cfg(feature = "test-support")]
        let s = test_support::faulty(&self.inner, &seg.id, s)?;
        Ok(Box::pin(s.map(move |chunk| {
            let _ = &pin;
            chunk
        })))
    }

    /// [`Self::local_source`] of `seg`, hashing what it yields: once it has ended well, the MD5 is
    /// in the receiver.
    pub async fn hashed_source(
        &self,
        seg: &SegRef,
    ) -> Result<(ByteStream, oneshot::Receiver<[u8; 16]>)> {
        Ok(hashed(self.local_source(seg).await?, |_| true))
    }

    /// [`Self::hashed_source`] of segment `n` of `job`. If with it every segment of `job` was read
    /// and they aren't what the file was stored with, it ends with [`Altered`] instead, so a
    /// sender that reads to the end before it uploads never uploads the last of them.
    pub async fn checked_source(
        &self,
        job: &BackupJob,
        n: usize,
    ) -> Result<(ByteStream, oneshot::Receiver<[u8; 16]>)> {
        let src = self.local_source(&job.segments[n]).await?;
        let others_read = (0..job.md5s.len()).all(|i| i == n || job.md5s[i].is_some());
        let last = others_read.then(|| job.clone());
        Ok(hashed(src, move |md5| {
            last.is_none_or(|mut job| {
                job.md5s[n] = Some(md5);
                job.holds() != Some(false)
            })
        }))
    }

    /// Read local segment `seg` to its end, as [`Self::local_source`]'s caller would, for its MD5.
    /// Opening it refuses one that holds less than its size. No faster than `limit`.
    pub async fn local_md5(&self, seg: &SegRef, limit: &ReadLimit) -> Result<[u8; 16]> {
        let mut src = self.local_source(seg).await?;
        let mut md5 = Md5::new();
        while let Some(chunk) = src.next().await {
            let chunk = chunk?;
            limit.take(chunk.len() as u64).await;
            md5.update(&chunk);
        }
        Ok(md5.finalize().into())
    }

    /// Journal that segment `seg` of `job` is about to go off-host as file `file_id`,
    /// sealing to `sealed_size` bytes. Returns before the first byte may leave.
    pub async fn begin_segment_send(
        &self,
        job: &BackupJob,
        seg: &str,
        file_id: &str,
        sealed_size: u64,
    ) -> Result<()> {
        let (job, seg, file_id) = (job.clone(), seg.to_string(), file_id.to_string());
        self.inner
            .ixw(move |ix| ix.begin_segment_send(&job, &seg, &file_id, sealed_size, now_secs()))
            .await
    }

    /// `seg`'s upload is at the provider as `sent`, its bytes read with MD5 `md5`: record it and
    /// end its journal row.
    pub async fn finish_segment_send(
        &self,
        seg: &str,
        sent: &SentSegment,
        md5: [u8; 16],
    ) -> Result<()> {
        let (seg, sent) = (seg.to_string(), sent.clone());
        self.inner
            .ixw(move |ix| ix.finish_segment_send(&seg, &sent, md5, now_secs()))
            .await
    }

    /// [`Self::finish_segment_send`] of the last of `job`'s segments to go and [`Self::mark_sent`]
    /// of `job`, both or neither.
    pub async fn finish_version_send(
        &self,
        job: &BackupJob,
        seg: &str,
        sent: &SentSegment,
        md5: [u8; 16],
    ) -> Result<MarkOutcome> {
        let (job, seg, sent) = (job.clone(), seg.to_string(), sent.clone());
        self.inner
            .ixw(move |ix| ix.finish_version_send(&job, &seg, &sent, md5, now_secs()))
            .await
    }

    /// [`Self::begin_segment_send`] of all of `files` in one commit, or of none.
    pub async fn begin_group_send(&self, files: Vec<GroupUpload>) -> Result<()> {
        self.inner
            .ixw(move |ix| ix.begin_group_send(&files, now_secs()))
            .await
    }

    /// [`Self::finish_version_send`] of all of `sent`, and [`Self::abandon_segment_send`] of the
    /// segments `never`, in one commit, or none of it. Each version's outcome is its own, in order.
    pub async fn finish_group_send(
        &self,
        sent: Vec<GroupSent>,
        never: Vec<String>,
    ) -> Result<Vec<MarkOutcome>> {
        self.inner
            .ixw(move |ix| ix.finish_group_send(&sent, &never, now_secs()))
            .await
    }

    /// `seg`'s file is known not to be at the provider: drop its journal row. Returns
    /// whether it was pending.
    pub async fn abandon_segment_send(&self, seg: &str) -> Result<bool> {
        let seg = seg.to_string();
        self.inner
            .ixw(move |ix| ix.abandon_segment_send(&seg))
            .await
    }

    /// Up to `limit` uploads begun and not finished, after segment `after`, for resolving at
    /// the provider after a restart (or counting at a delete).
    pub async fn pending_sends(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PendingSend>> {
        let after = after.map(str::to_string);
        self.inner
            .ix(move |ix| ix.pending_sends(after.as_deref(), limit))
            .await
    }

    /// The versions with an upload begun and not finished (bucket, key, change): none can be sent
    /// until it is known what became of it.
    pub async fn pending_versions(&self) -> Result<HashSet<(String, String, u64)>> {
        self.inner.ix(|ix| ix.pending_versions()).await
    }

    /// The uploads of `job`'s segments `segs` hold bytes other than were stored: nothing will name
    /// them, and the segments may be sent again.
    pub async fn discard_uploads(&self, job: &BackupJob, segs: &[String]) -> Result<()> {
        let (job, segs) = (job.clone(), segs.to_vec());
        self.inner
            .ixw(move |ix| ix.discard_uploads(&job, &segs))
            .await
    }

    /// Every segment of `job` is off-host: name it, if it still may be. See [`MarkOutcome`].
    pub async fn mark_sent(&self, job: &BackupJob) -> Result<MarkOutcome> {
        let job = job.clone();
        self.inner.ixw(move |ix| ix.mark_sent(&job)).await
    }

    /// Give up on `job` for now; its uploads go to the outbox unless it is still live.
    pub async fn release_job(&self, job: &BackupJob) -> Result<usize> {
        let job = job.clone();
        self.inner.ixw(move |ix| ix.release_job(&job)).await
    }

    /// [`Self::release_job`] of all of `jobs` in one commit.
    pub async fn release_jobs(&self, jobs: &[BackupJob]) -> Result<usize> {
        let jobs = jobs.to_vec();
        self.inner.ixw(move |ix| ix.release_jobs(&jobs)).await
    }

    /// With no send in flight, one page of sent files after segment `after`: those of
    /// versions neither named nor live go to the outbox, those of live versions not named are
    /// handed back for the ledger. See [`SettlePage`].
    pub async fn settle_uploads(&self, after: Option<&str>, limit: usize) -> Result<SettlePage> {
        let after = after.map(str::to_string);
        self.inner
            .ixw(move |ix| ix.settle_uploads(after.as_deref(), limit))
            .await
    }

    /// The files a send of `job` left that nothing counts yet, keyed by file id: for a sender
    /// letting go of `job` (cut, failed, or overwritten), before its booking goes back. Its
    /// uploads in flight count from `now`, the counting time (see the index's `job_uploads`).
    pub async fn job_uploads(
        &self,
        job: &BackupJob,
        now: u64,
    ) -> Result<Vec<(String, UnnamedSegment)>> {
        let job = job.clone();
        self.inner.ix(move |ix| ix.job_uploads(&job, now)).await
    }

    /// Up to `n` outbox rows `(file id, row)`, for the ledger to key by file id.
    pub async fn drain_unnamed(&self, n: usize) -> Result<Vec<(String, UnnamedSegment)>> {
        self.inner.ix(move |ix| ix.drain_unnamed(n)).await
    }

    /// The ledger has recorded the outbox rows of file ids `ids`. None commits nothing.
    pub async fn forget_unnamed(&self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let ids = ids.to_vec();
        self.inner.ixw(move |ix| ix.forget_unnamed(&ids)).await
    }

    /// Write the index copy an off-host backup ships to `dst` (which must not exist) and
    /// return what it names. Unlike [`snapshot_index`](Self::snapshot_index) the copy holds
    /// only versions already off-host: each key's sent version, or its slow-tier one;
    /// live versions not yet sent are counted in [`BackupView::not_backed_up_count`]. One read
    /// transaction, so reads and writes carry on meanwhile; see `index::backup_view`. The
    /// copy opens as the index of a root with [`open`](Self::open).
    pub async fn backup_snapshot(&self, dst: &Path) -> Result<BackupView> {
        let dst = dst.to_path_buf();
        self.inner.ix(move |ix| ix.backup_snapshot(&dst)).await
    }

    /// `(sealed bytes, versions)` the sent rows name. O(1).
    pub async fn backup_named(&self) -> Result<(u64, u64)> {
        self.inner.ix(|ix| ix.backup_named()).await
    }

    /// How many live versions wait to go off-host, their bytes, and since about when. O(1).
    pub async fn waiting_files(&self) -> Result<WaitingFiles> {
        self.inner.ix(|ix| ix.waiting_files()).await
    }

    /// That, the slow tier's totals and [`Self::backup_copy_seq`], as of one instant. O(1).
    pub async fn backup_standing(&self) -> Result<BackupStanding> {
        self.inner.ix(|ix| ix.backup_standing()).await
    }

    /// Up to `limit` of them after `cursor`, a page's `next`.
    pub async fn waiting_page(&self, cursor: Option<&str>, limit: usize) -> Result<WaitingPage> {
        let cursor = cursor.map(str::to_string);
        self.inner
            .ix(move |ix| ix.waiting_page(cursor.as_deref(), limit))
            .await
    }

    /// Those whose `since_unix` `overdue` says is too long ago, among the first `limit`.
    pub async fn overdue_files(
        &self,
        overdue: impl Fn(Option<u64>) -> bool + Send + 'static,
        limit: usize,
    ) -> Result<OverdueFiles> {
        self.inner
            .ix(move |ix| ix.overdue_files(overdue, limit))
            .await
    }

    /// `(copy seq, the one the last off-host copy held)`: equal means an index copy now would
    /// hold exactly what the last one did. O(1).
    pub async fn backup_copy_seq(&self) -> Result<(u64, Option<u64>)> {
        self.inner.ix(|ix| ix.backup_copy_seq()).await
    }

    /// A copy holding [`BackupView::copy_seq`] `seq` is off-host. Only ever raised.
    pub async fn record_backup_copied(&self, seq: u64) -> Result<()> {
        self.inner.ixw(move |ix| ix.record_backup_copied(seq)).await
    }

    /// Every sealed part list the engine knows, by list file id.
    pub async fn part_lists(&self) -> Result<Vec<(String, crate::PartListRow)>> {
        self.inner.ix(|ix| ix.part_lists()).await
    }

    /// Part list `row` is off-host: record it and point `members`, `(segment, file id)`, at
    /// it. Returns how many still held that file and now point at it.
    pub async fn record_part_list(
        &self,
        row: &crate::PartListRow,
        members: Vec<(String, String)>,
    ) -> Result<u64> {
        let row = row.clone();
        self.inner
            .ixw(move |ix| ix.record_part_list(&row, &members))
            .await
    }

    /// The provider lost the files of `lost`, `(segment, file id)`: unname their versions and
    /// queue them to be sent again, and forget the lists holding them, in one transaction.
    /// Returns how many were still the engine's. See `index::backup_lost`.
    pub async fn lost_parts(&self, lost: &[(String, String)]) -> Result<u64> {
        let lost = lost.to_vec();
        self.inner.ixw(move |ix| ix.lost_parts(&lost)).await
    }

    /// Forget part lists `ids` (compacted, or missing at the provider): their members read
    /// as unlisted.
    pub async fn forget_part_lists(&self, ids: &[String]) -> Result<()> {
        let ids = ids.to_vec();
        self.inner.ixw(move |ix| ix.forget_part_lists(&ids)).await
    }
}

/// `src`, and the MD5 of all it yielded once it has ended, if `ok` takes that; else it ends with
/// [`Altered`].
fn hashed(
    src: ByteStream,
    ok: impl FnOnce([u8; 16]) -> bool + Send + 'static,
) -> (ByteStream, oneshot::Receiver<[u8; 16]>) {
    let (tx, rx) = oneshot::channel();
    let state = Some((src, Md5::new(), ok, tx));
    let out = futures_util::stream::unfold(state, |state| async move {
        let (mut src, mut md5, ok, tx) = state?;
        match src.next().await {
            Some(Ok(chunk)) => {
                md5.update(&chunk);
                Some((Ok(chunk), Some((src, md5, ok, tx))))
            }
            Some(Err(e)) => Some((Err(e), None)),
            None => {
                let md5 = md5.finalize().into();
                if !ok(md5) {
                    return Some((Err(Altered::error()), None));
                }
                let _ = tx.send(md5); // a reader that went away wants none
                None
            }
        }
    });
    (Box::pin(out), rx)
}

/// Reads that fail as a disk or a server in trouble makes them, which no file can be made to.
#[cfg(feature = "test-support")]
pub(super) mod test_support {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Notify;

    /// What is wrong with a segment's reads; the numbers are OS errors.
    #[derive(Clone, Debug)]
    pub enum ReadFault {
        /// It can't be opened.
        Open(i32),
        /// It opens at its size, and yields no byte.
        Read(i32),
        /// Its first byte waits: the first `Notify` says it does, the second ends that. Then it
        /// fails so, or reads well.
        Hold(Arc<Notify>, Arc<Notify>, Option<i32>),
    }

    impl ObjectStore {
        /// `hook` is asked before each index commit from now on. False fails that one, as if the
        /// server had died just before it.
        pub fn set_commit_hook(&self, hook: impl Fn() -> bool + Send + 'static) {
            *self.inner.index.commit_hook.lock().unwrap() = Some(Box::new(hook));
        }

        /// From now on [`Self::local_source`] of `segment` fails so (`None`: no longer).
        pub fn set_read_fault(&self, segment: &str, fault: Option<ReadFault>) {
            let mut faults = self.inner.faults.lock().unwrap();
            match fault {
                Some(f) => faults.insert(segment.to_string(), f),
                None => faults.remove(segment),
            };
        }
    }

    pub(super) fn faulty(shared: &Shared, id: &str, s: ByteStream) -> std::io::Result<ByteStream> {
        let os = std::io::Error::from_raw_os_error;
        let failing = move |e| Box::pin(futures_util::stream::iter([Err(os(e))]));
        match shared.faults.lock().unwrap().get(id).cloned() {
            None => Ok(s),
            Some(ReadFault::Open(e)) => Err(os(e)),
            Some(ReadFault::Read(e)) => Ok(failing(e)),
            Some(ReadFault::Hold(held, go_on, then)) => {
                let wait = futures_util::stream::once(async move {
                    held.notify_one();
                    go_on.notified().await;
                    match then {
                        Some(e) => failing(e),
                        None => s,
                    }
                });
                Ok(Box::pin(wait.flatten()))
            }
        }
    }
}
