//! The index side of sending local files off-host. The server's sender takes a queued
//! version, uploads each segment as its own file and then names the version; each step is
//! one transaction, so a crash between any two leaves state the next start resolves:
//!
//! 1. [`Index::begin_segment_send`] journals the file's id in `send_pending` BEFORE its
//!    first byte, so a crash leaves a name to look up at the provider
//!    ([`Index::pending_sends`]): there, it is finished or abandoned.
//! 2. [`Index::finish_segment_send`] records the file in `segment_sent` and drops the
//!    journal row in one transaction. For the last segment that is step 3's too
//!    ([`Index::finish_version_send`]): a commit less for every file.
//! 3. [`Index::mark_sent`] names the version iff it is still this incarnation of the key
//!    (`born <= change`), no newer one is named, and the live one is not remote. A version
//!    a customer overwrote meanwhile is still named: it is the newest one off-host, and
//!    the newer one stays queued, from the change after the named one. Otherwise its
//!    files go to the outbox. One whose segments weren't read as they were stored, by the MD5s
//!    step 2 recorded, is not named either: its files stay for it as an unfinished send's do.
//!
//! Small files take each step together, a group in one transaction ([`super::backup_group`]).
//!
//! Uploads of a version that is never named (the sender gave up, or died, while a newer
//! version replaced it) go to the outbox through [`Index::release_job`] or, after a
//! restart, [`Index::settle_uploads`]. Until then they are in neither the named counters
//! nor the outbox: a sender letting go of a version reads them ([`Index::job_uploads`]),
//! and a restart or a delete ([`Index::settle_uploads`], [`Index::pending_sends`]), for
//! the ledger to count by file id.

use super::backup::*;
use super::*;
use crate::store::{
    BackupJob, MarkOutcome, PendingSend, SentSegment, SettlePage, UnnamedSegment, now_secs,
};
use std::collections::HashSet;
use std::ops::Bound;

/// Rows from `after` (exclusive), or from the start.
fn from(after: Option<&str>) -> (Bound<&str>, Bound<&str>) {
    (
        after.map_or(Bound::Unbounded, Bound::Excluded),
        Bound::Unbounded,
    )
}

/// [`Index::begin_segment_send`], in the caller's transaction.
pub(super) fn begin_in(
    w: &WriteTransaction,
    job: &BackupJob,
    seg: &str,
    file_id: &str,
    sealed_size: u64,
    now: u64,
) -> Result<()> {
    let bad = |why: String| Err(ObjectError::InvalidArgument(why));
    if file_id.is_empty() {
        return bad("an upload needs a file id".into());
    }
    let Some(pos) = job.segments.iter().position(|s| s.id == seg) else {
        return bad(format!("segment {seg} is not in the version being sent"));
    };
    if job.segments[pos].remote.is_some() {
        return bad(format!("segment {seg} is remote"));
    }
    if segment_sent(w, seg)?.is_some() {
        return bad(format!("segment {seg} is already sent"));
    }
    // The outbox is keyed by file id: a reused id would overwrite a sent file's row
    // and its locked bytes would go uncounted. The sender mints a fresh id per upload.
    if w.open_table(BACKUP_UNNAMED)?.get(file_id)?.is_some() {
        return bad(format!("file id {file_id} was already used"));
    }
    let mut p = w.open_table(SEND_PENDING)?;
    if let Some(v) = p.get(seg)? {
        let row = serde_json::from_slice::<SendPendingRow>(v.value()).ok();
        return match row {
            Some(r) if r.file_id == file_id => Ok(()),
            _ => bad(format!("segment {seg} is already being sent")),
        };
    }
    let row = SendPendingRow {
        file_id: file_id.to_string(),
        since: now,
        sealed_size,
        owner: Owner {
            bucket: job.bucket.clone(),
            key: job.key.clone(),
            change: job.change,
            first: pos == 0,
        },
    };
    p.insert(seg, json(&row).as_slice())?;
    Ok(())
}

/// [`Index::release_job`], in the caller's transaction.
pub(super) fn release_in(w: &WriteTransaction, job: &BackupJob) -> Result<usize> {
    let k = obj_key(&job.bucket, &job.key);
    let live = key_state(w, &k)?.is_some_and(|s| s.change == job.change);
    let named = sent_row(w, &k)?.is_some_and(|s| s.change == job.change);
    if live || named {
        return Ok(0);
    }
    let mut n = 0;
    for s in &job.segments {
        if segment_sent(w, &s.id)?.is_some_and(|r| r.owner.change == job.change) {
            unname_segment(w, &s.id)?;
            n += 1;
        }
    }
    Ok(n)
}

/// [`Index::finish_segment_send`], in the caller's transaction.
pub(super) fn finish_in(
    w: &WriteTransaction,
    seg: &str,
    sent: &SentSegment,
    md5: [u8; 16],
    now: u64,
) -> Result<()> {
    let pending = w
        .open_table(SEND_PENDING)?
        .remove(seg)?
        .and_then(|v| serde_json::from_slice::<SendPendingRow>(v.value()).ok());
    let Some(pending) = pending.filter(|p| p.file_id == sent.file_id) else {
        return Err(ObjectError::InvalidArgument(format!(
            "segment {seg} is not pending as file {}",
            sent.file_id
        )));
    };
    let row = SegmentSentRow {
        sent: sent.clone(),
        sent_unix: now,
        owner: pending.owner,
        md5: Some(format!("{:032x}", u128::from_be_bytes(md5))),
    };
    w.open_table(SEGMENT_SENT)?
        .insert(seg, json(&row).as_slice())?;
    Ok(())
}

/// [`Index::mark_sent`], in the caller's transaction, whose own writes it sees.
pub(super) fn mark_in(w: &WriteTransaction, job: &BackupJob) -> Result<MarkOutcome> {
    let k = obj_key(&job.bucket, &job.key);
    let sent = sent_row(w, &k)?;
    if sent.as_ref().is_some_and(|s| s.change == job.change) {
        return Ok(MarkOutcome::AlreadyNamed);
    }
    let mut md5s = Vec::with_capacity(job.segments.len());
    for s in &job.segments {
        let row = segment_sent(w, &s.id)?.filter(|r| {
            r.owner.change == job.change && r.owner.bucket == job.bucket && r.owner.key == job.key
        });
        md5s.push(row.as_ref().and_then(SegmentSentRow::md5));
        if s.remote.is_some() || row.is_none() {
            return Err(ObjectError::InvalidArgument(format!(
                "{}/{}: segment {} was not sent for change {}",
                job.bucket, job.key, s.id, job.change
            )));
        }
    }
    let state = key_state(w, &k)?;
    let live_remote = w
        .open_table(MANIFESTS)?
        .get(k.as_slice())?
        .and_then(|v| segments_of(v.value()))
        .is_some_and(|m| m.iter().any(|s| s.remote.is_some()));
    let may = state.is_some_and(|s| s.born <= job.change && job.change <= s.change)
        && sent.as_ref().is_none_or(|s| s.change < job.change)
        && !live_remote;
    if !may {
        for s in &job.segments {
            unname_segment(w, &s.id)?;
        }
        return Ok(MarkOutcome::Stale);
    }
    // The rows', not the job's own: they are of what is off-host.
    let read = BackupJob {
        md5s,
        ..job.clone()
    };
    let holds = read.holds();
    if holds == Some(false) {
        return Ok(MarkOutcome::Altered);
    }
    unname_sent(w, &k)?;
    let row = SentRow {
        change: job.change,
        meta: job.meta.clone(),
        manifest: job.segments.clone(),
        checked: holds == Some(true),
    };
    name_sent(w, &k, &row)?;
    if let Some(s) = state {
        // `job.change < s.change` in the else arm, so `+ 1` can't overflow. A place
        // taken after `job` (a slow-class gap) is kept: the wait began there. By the
        // clock it began with the first version after `job`, whose time nothing
        // keeps: the live one's is at most this send too late.
        let next = if s.change == job.change {
            KeyState::settled(s.born, s.change)
        } else {
            let live = w
                .open_table(OBJECTS)?
                .get(k.as_slice())?
                .and_then(|v| serde_json::from_slice::<ObjectMeta>(v.value()).ok());
            let since = live.map(|m| m.last_modified);
            KeyState {
                queued_at: s.queued_at.map(|at| at.max(job.change + 1)),
                waiting_unix: waiting_from(since, now_secs()),
                ..s
            }
        };
        set_state(w, &k, state, Some(next))?;
    }
    Ok(match holds {
        Some(_) => MarkOutcome::Named,
        None => MarkOutcome::NamedUnchecked,
    })
}

impl Index {
    /// Up to `limit` queued keys, longest waiting first, each as its live version, read in
    /// the same transaction as the queue. Those marked unreadable at a time `held` says so of
    /// are passed over, at the cost of one row each.
    pub fn next_backup_batch(
        &self,
        limit: usize,
        held: impl Fn(u64) -> bool,
    ) -> Result<Vec<BackupJob>> {
        let r = self.db.begin_read()?;
        let (objects, manifests) = (r.open_table(OBJECTS)?, r.open_table(MANIFESTS)?);
        let (seg_sent, ks) = (r.open_table(SEGMENT_SENT)?, r.open_table(KEY_STATE)?);
        let mut out = Vec::new();
        for item in r.open_table(BACKUP_QUEUE)?.iter()? {
            if out.len() == limit {
                break;
            }
            let (q, _) = item?;
            // Every queued key has a readable row (`track` checks before queueing); one
            // that doesn't is passed over rather than wedging the queue.
            let Some((_, k)) = split_queue_key(q.value()) else {
                continue;
            };
            let Some((bucket, key)) = split_obj_key(k) else {
                continue;
            };
            let Some(KeyState {
                change,
                unreadable_unix,
                ..
            }) = ks
                .get(k)?
                .and_then(|v| serde_json::from_slice::<KeyState>(v.value()).ok())
            else {
                continue;
            };
            if unreadable_unix.is_some_and(&held) {
                continue;
            }
            let meta = objects
                .get(k)?
                .and_then(|v| serde_json::from_slice::<ObjectMeta>(v.value()).ok());
            let segments = manifests.get(k)?.and_then(|v| segments_of(v.value()));
            let (Some(meta), Some(segments)) = (meta, segments) else {
                continue;
            };
            let (mut uploaded, mut md5s) = (Vec::new(), Vec::new());
            for s in &segments {
                let row = seg_sent
                    .get(s.id.as_str())?
                    .and_then(|v| serde_json::from_slice::<SegmentSentRow>(v.value()).ok());
                let row = row.filter(|r| r.owner.change == change);
                md5s.push(row.as_ref().and_then(SegmentSentRow::md5));
                if row.is_some() {
                    uploaded.push(s.id.clone());
                }
            }
            out.push(BackupJob {
                bucket: bucket.to_string(),
                key: key.to_string(),
                change,
                meta,
                segments,
                uploaded,
                md5s,
                unreadable_unix,
            });
        }
        Ok(out)
    }

    /// Mark `job` as unreadable here at `at`, or no longer (`None`). It keeps its queue place.
    /// `altered`: its bytes could be read, but aren't those stored. Returns whether it is still
    /// its key's live version, waiting: if not, nothing changed, and its bytes may be gone because
    /// the tenant replaced it.
    pub fn note_unreadable(&self, job: &BackupJob, at: Option<u64>, altered: bool) -> Result<bool> {
        let k = obj_key(&job.bucket, &job.key);
        self.write(|w| {
            let prev = key_state(w, &k)?;
            let Some(s) = prev.filter(|s| s.change == job.change && s.queued_at.is_some()) else {
                return Ok(false);
            };
            let next = KeyState {
                unreadable_unix: at,
                altered: altered && at.is_some(),
                ..s
            };
            set_state(w, &k, prev, Some(next))?;
            Ok(true)
        })
    }

    /// When, as of `now`, the `n`-th longest untried of the files marked unreadable was last
    /// tried, or the last of them if there are fewer; `None` if there are none. A time still to
    /// come, from a clock since set right, is taken for 0. O(queue) while any are marked.
    pub fn unreadable_tried(&self, n: usize, now: u64) -> Result<Option<u64>> {
        let r = self.db.begin_read()?;
        if r.open_table(META)?.get(UNREADABLE_FILES)?.is_none() {
            return Ok(None);
        }
        let ks = r.open_table(KEY_STATE)?;
        let mut tried = Vec::new();
        for item in r.open_table(BACKUP_QUEUE)?.iter()? {
            let (q, _) = item?;
            let state = match split_queue_key(q.value()) {
                Some((_, k)) => ks.get(k)?,
                None => None,
            };
            tried.extend(
                state
                    .and_then(|v| serde_json::from_slice::<KeyState>(v.value()).ok())
                    .and_then(|s| s.unreadable_unix)
                    .map(|t| if t > now { 0 } else { t }),
            );
        }
        tried.sort_unstable();
        Ok(tried.get(n.max(1) - 1).or(tried.last()).copied())
    }

    /// Journal that segment `seg` of `job` is about to be uploaded as file `file_id`, sealing
    /// to `sealed_size` bytes. Must commit before the first byte leaves. A repeat with the
    /// same file id is a no-op; a different one is refused (the earlier upload would be lost
    /// track of), as is a segment already sent.
    pub fn begin_segment_send(
        &self,
        job: &BackupJob,
        seg: &str,
        file_id: &str,
        sealed_size: u64,
        now: u64,
    ) -> Result<()> {
        self.write(|w| begin_in(w, job, seg, file_id, sealed_size, now))
    }

    /// The upload of `seg` is at the provider as `sent`, its bytes read with MD5 `md5`: record
    /// the file and drop the journal row, in one transaction. Refused unless `seg` is pending as
    /// `sent.file_id`.
    pub fn finish_segment_send(
        &self,
        seg: &str,
        sent: &SentSegment,
        md5: [u8; 16],
        now: u64,
    ) -> Result<()> {
        self.write(|w| finish_in(w, seg, sent, md5, now))
    }

    /// [`finish_segment_send`](Self::finish_segment_send) of `job`'s last segment to go and
    /// [`mark_sent`](Self::mark_sent) of `job`, in one transaction. If `job` can't be judged
    /// neither is done: the upload stays journalled, for the next start or pass to look up.
    pub fn finish_version_send(
        &self,
        job: &BackupJob,
        seg: &str,
        sent: &SentSegment,
        md5: [u8; 16],
        now: u64,
    ) -> Result<MarkOutcome> {
        self.write(|w| {
            finish_in(w, seg, sent, md5, now)?;
            mark_in(w, job)
        })
    }

    /// Drop `seg`'s journal row: its file is known not to be at the provider. Returns
    /// whether it was pending.
    pub fn abandon_segment_send(&self, seg: &str) -> Result<bool> {
        self.write(|w| Ok(w.open_table(SEND_PENDING)?.remove(seg)?.is_some()))
    }

    /// The versions with an upload begun and not finished.
    pub fn pending_versions(&self) -> Result<HashSet<(String, String, u64)>> {
        let mut out = HashSet::new();
        for item in self.db.begin_read()?.open_table(SEND_PENDING)?.iter()? {
            let (id, v) = item?;
            let row: SendPendingRow = serde_json::from_slice(v.value())
                .map_err(|_| ObjectError::CorruptMeta(id.value().to_string()))?;
            out.insert((row.owner.bucket, row.owner.key, row.owner.change));
        }
        Ok(out)
    }

    /// Up to `limit` uploads begun and not finished, in segment order after `after`, for the
    /// server to resolve after a restart (or to count at a delete).
    pub fn pending_sends(&self, after: Option<&str>, limit: usize) -> Result<Vec<PendingSend>> {
        let r = self.db.begin_read()?;
        let (manifests, ks) = (r.open_table(MANIFESTS)?, r.open_table(KEY_STATE)?);
        let mut out = Vec::new();
        for item in r
            .open_table(SEND_PENDING)?
            .range::<&str>(from(after))?
            .take(limit)
        {
            let (id, v) = item?;
            let row: SendPendingRow = serde_json::from_slice(v.value())
                .map_err(|_| ObjectError::CorruptMeta(id.value().to_string()))?;
            let segment = id.value().to_string();
            let k = obj_key(&row.owner.bucket, &row.owner.key);
            let live = ks
                .get(k.as_slice())?
                .and_then(|v| serde_json::from_slice::<KeyState>(v.value()).ok())
                .filter(|s| s.change == row.owner.change)
                .and_then(|_| manifests.get(k.as_slice()).ok().flatten())
                .and_then(|m| segments_of(m.value()))
                .and_then(|segs| segs.into_iter().find(|s| s.id == segment))
                .filter(|s| s.remote.is_none());
            out.push(PendingSend {
                segment,
                file_id: row.file_id,
                since: row.since,
                sealed_size: row.sealed_size,
                bucket: row.owner.bucket,
                key: row.owner.key,
                change: row.owner.change,
                live,
            });
        }
        Ok(out)
    }

    /// Forget the uploads of `job`'s segments `segs`, read before they were as stored: they go to
    /// the outbox, and the segments may be sent again. Nothing of a named version is touched.
    pub fn discard_uploads(&self, job: &BackupJob, segs: &[String]) -> Result<()> {
        let k = obj_key(&job.bucket, &job.key);
        self.write(|w| {
            if sent_row(w, &k)?.is_some_and(|s| s.change == job.change) {
                return Ok(());
            }
            for id in segs {
                if segment_sent(w, id)?.is_some_and(|r| r.owner.change == job.change) {
                    unname_segment(w, id)?;
                }
            }
            Ok(())
        })
    }

    /// Every segment of `job` is off-host: name it as its key's sent version if it still
    /// may be (module docs), unnaming the one it replaces; else its files go to the outbox.
    /// Dequeues the key if `job` is still its live version; else the live one waits from
    /// the change after `job`, its first unsent one as far as the queue is concerned.
    pub fn mark_sent(&self, job: &BackupJob) -> Result<MarkOutcome> {
        self.write(|w| mark_in(w, job))
    }

    /// The sender gives up on `job` for now. If it is still its key's live version it stays
    /// queued and keeps its uploads for the retry; if it is the named one (its mark landed
    /// and the reply was lost, or a duplicate job) they are what names it; otherwise
    /// nothing will name them, and they go to the outbox. Returns how many did.
    pub fn release_job(&self, job: &BackupJob) -> Result<usize> {
        self.write(|w| release_in(w, job))
    }

    /// Up to `limit` rows of `segment_sent` after `after`: move to the outbox each sent file
    /// of a version neither named nor live (what a sender that died mid-version leaves once
    /// the key changed), and hand back each of a live version not named, for the ledger. Only
    /// while no send is in flight (a pass's start, a delete): a version being sent for is in
    /// neither state yet. Bounded per call, so a sweep holds the index for one page at a time.
    pub fn settle_uploads(&self, after: Option<&str>, limit: usize) -> Result<SettlePage> {
        self.write(|w| {
            let (mut page, mut orphans, mut read) = (SettlePage::default(), Vec::new(), 0);
            {
                let (ss, ks, sent) = (
                    w.open_table(SEGMENT_SENT)?,
                    w.open_table(KEY_STATE)?,
                    w.open_table(BACKUP_SENT)?,
                );
                for item in ss.range::<&str>(from(after))?.take(limit) {
                    let (id, v) = item?;
                    read += 1;
                    page.next = Some(id.value().to_string());
                    let Ok(row) = serde_json::from_slice::<SegmentSentRow>(v.value()) else {
                        continue;
                    };
                    let k = obj_key(&row.owner.bucket, &row.owner.key);
                    let named = sent
                        .get(k.as_slice())?
                        .and_then(|v| serde_json::from_slice::<SentRow>(v.value()).ok())
                        .is_some_and(|s| s.change == row.owner.change);
                    let live = ks
                        .get(k.as_slice())?
                        .and_then(|v| serde_json::from_slice::<KeyState>(v.value()).ok())
                        .is_some_and(|s| s.change == row.owner.change);
                    match (named, live) {
                        (true, _) => {}
                        (false, true) => page
                            .unnamed
                            .push((row.sent.file_id.clone(), unnamed_of(id.value(), &row))),
                        (false, false) => orphans.push(id.value().to_string()),
                    }
                }
            }
            if read < limit {
                page.next = None;
            }
            for id in &orphans {
                unname_segment(w, id)?;
            }
            page.moved = orphans.len();
            Ok(page)
        })
    }

    /// The files `job`'s send left that nothing counts: unless `job` is its key's named
    /// version (the named counters hold it), each segment sent for it and each upload
    /// journalled for it, at its journalled size and from `now`: its lock starts when it
    /// completes, and an upload let go of has completed by now or never will (its start would
    /// end the tail before the lock). Keyed by file id; for a sender letting go of `job`,
    /// before its booking is given back.
    pub fn job_uploads(&self, job: &BackupJob, now: u64) -> Result<Vec<(String, UnnamedSegment)>> {
        let r = self.db.begin_read()?;
        let k = obj_key(&job.bucket, &job.key);
        let named = r
            .open_table(BACKUP_SENT)?
            .get(k.as_slice())?
            .and_then(|v| serde_json::from_slice::<SentRow>(v.value()).ok())
            .is_some_and(|s| s.change == job.change);
        if named {
            return Ok(Vec::new());
        }
        let ours = |o: &Owner| o.change == job.change && o.bucket == job.bucket && o.key == job.key;
        let (ss, p) = (r.open_table(SEGMENT_SENT)?, r.open_table(SEND_PENDING)?);
        let mut out = Vec::new();
        for s in &job.segments {
            let sent = ss
                .get(s.id.as_str())?
                .and_then(|v| serde_json::from_slice::<SegmentSentRow>(v.value()).ok());
            if let Some(row) = sent.filter(|r| ours(&r.owner)) {
                out.push((row.sent.file_id.clone(), unnamed_of(&s.id, &row)));
            }
            let pending = p
                .get(s.id.as_str())?
                .and_then(|v| serde_json::from_slice::<SendPendingRow>(v.value()).ok());
            if let Some(row) = pending.filter(|r| ours(&r.owner)) {
                let u = UnnamedSegment {
                    segment: s.id.clone(),
                    sealed_bytes: row.sealed_size,
                    files: u64::from(row.owner.first),
                    sent_unix: now,
                };
                out.push((row.file_id, u));
            }
        }
        Ok(out)
    }

    /// Up to `n` outbox rows `(file id, row)`, in file-id order, for the ledger to record
    /// before [`forget_unnamed`](Self::forget_unnamed). A repeat after a crash hands out
    /// the same rows again: the ledger keys them by file id, unique per upload, so each
    /// off-host file is counted exactly once even if its segment was sent twice.
    pub fn drain_unnamed(&self, n: usize) -> Result<Vec<(String, UnnamedSegment)>> {
        let r = self.db.begin_read()?;
        let mut out = Vec::new();
        for item in r.open_table(BACKUP_UNNAMED)?.iter()?.take(n) {
            let (id, v) = item?;
            let row = serde_json::from_slice(v.value())
                .map_err(|_| ObjectError::CorruptMeta(id.value().to_string()))?;
            out.push((id.value().to_string(), row));
        }
        Ok(out)
    }

    /// The ledger has recorded the outbox rows of file ids `ids`: drop them.
    pub fn forget_unnamed(&self, ids: &[String]) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(BACKUP_UNNAMED)?;
            for id in ids {
                t.remove(id.as_str())?;
            }
            Ok(())
        })
    }

    /// Sealed bytes and versions the sent rows name: what the index copies hold off-host.
    pub fn backup_named(&self) -> Result<(u64, u64)> {
        let r = self.db.begin_read()?;
        let m = r.open_table(META)?;
        let get = |n: &str| -> Result<u64> { Ok(m.get(n)?.map_or(0, |v| v.value())) };
        Ok((get(NAMED_BYTES)?, get(NAMED_FILES)?))
    }

    /// Make every sent segment look sent before its MD5 was recorded.
    #[cfg(test)]
    pub fn forget_md5s(&self) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(SEGMENT_SENT)?;
            let mut rows = Vec::new();
            for item in t.iter()? {
                let (id, v) = item?;
                let mut row: SegmentSentRow = serde_json::from_slice(v.value()).unwrap();
                row.md5 = None;
                rows.push((id.value().to_string(), row));
            }
            for (id, row) in rows {
                t.insert(id.as_str(), json(&row).as_slice())?;
            }
            Ok(())
        })
    }

    /// The key's sent version's change, if any.
    #[cfg(test)]
    pub fn sent_change(&self, bucket: &str, key: &str) -> Result<Option<u64>> {
        let r = self.db.begin_read()?;
        let v = r
            .open_table(BACKUP_SENT)?
            .get(obj_key(bucket, key).as_slice())?;
        Ok(
            v.and_then(|v| serde_json::from_slice::<SentRow>(v.value()).ok())
                .map(|s| s.change),
        )
    }
}
