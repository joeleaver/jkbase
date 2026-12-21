//! The index side of a move to the slow tier. The server's mover copies a queued object's
//! local segments to every remote target and then swaps the manifest here; this module
//! makes each step crash-safe and race-safe:
//!
//! 1. [`Index::add_remote_pending`] commits the new segment's id and copies BEFORE the
//!    first remote byte, so a crash leaves a row the sweep turns into remote garbage. A
//!    versioned target names a write only once it is done, so the row starts with each
//!    copy's target and object name and no version; [`Index::record_remote_versions`]
//!    fills the versions in after the uploads. A copy deleted before then is deleted by
//!    name, every version of it (the server's drainer lists them), so nothing leaks.
//! 2. [`Index::swap_to_remote`] switches the manifest in one transaction, and only if the
//!    object still has exactly the manifest the mover copied: a customer's overwrite or
//!    delete in between wins, and the copies become garbage instead.
//! 3. The local segments it displaced are not garbage yet — every index backup taken
//!    before the swap still points at them — so they wait in `local_awaiting_backup` until
//!    [`Index::release_local_after`] learns of a backup taken after the swap. "After" is
//!    the index's own swap sequence number, never a clock: a wall clock stepped back
//!    would make a backup taken before a swap look newer than it, and free local bytes
//!    the only off-host copy of the index still needs. The server also checks each
//!    swap's remote copies before freeing its local segments (`release`).

use super::release;
use super::*;
use crate::store::SwapOutcome;

/// Awaiting rows released per transaction; the caller loops until fewer come back.
pub(crate) const RELEASE_BATCH: usize = 10_000;

/// `meta` key: the sequence number of the last swap. Only ever grows.
pub(super) const SWAP_SEQ: &str = "tier.swap_seq";

impl Index {
    /// Record that remote segment `id` (plaintext `size` bytes) is about to be written to
    /// `copies`. Must commit before any byte reaches a target, so a copy's `version_id` may
    /// still be empty (see [`record_remote_versions`](Self::record_remote_versions)). The
    /// caller must finish (or abandon) the copy well within [`PENDING_ORPHAN_AGE`]: past it
    /// the remote sweep takes the row for a dead mover's and deletes the copies.
    pub fn add_remote_pending(
        &self,
        id: &str,
        size: u64,
        copies: &[RemoteCopy],
        now: u64,
    ) -> Result<()> {
        crate::segments::check_id(id)
            .map_err(|_| ObjectError::InvalidArgument(format!("segment id {id:?}")))?;
        check_copies(copies, Versions::MayBeUnwritten)?;
        self.write(|w| {
            // Ids are minted unique; a repeat is a mover bug that would let one row's
            // deletion take another's bytes, so every table that names a segment is
            // checked. A live local id is in none of them: the store checks its file.
            let clash = w.open_table(REMOTE_PENDING)?.get(id)?.is_some()
                || w.open_table(REMOTE_GARBAGE)?.get(id)?.is_some()
                || w.open_table(REMOTE_LIVE)?.get(id)?.is_some()
                || w.open_table(PENDING)?.get(id)?.is_some()
                || w.open_table(GARBAGE)?.get(id)?.is_some()
                || w.open_table(AWAITING_BACKUP)?.get(id)?.is_some()
                || w.open_table(SEGMENT_SENT)?.get(id)?.is_some()
                || w.open_table(SEND_PENDING)?.get(id)?.is_some()
                || w.open_table(BACKUP_UNNAMED)?.get(id)?.is_some();
            if clash {
                return Err(ObjectError::InvalidArgument(format!(
                    "segment id {id} is already in use"
                )));
            }
            let row = RemotePendingRow {
                since: now,
                size,
                copies: copies.to_vec(),
            };
            w.open_table(REMOTE_PENDING)?
                .insert(id, json(&row).as_slice())?;
            Ok(())
        })
    }

    /// The uploads of pending `id` are done: `copies` are the row's copies (same targets,
    /// object names and sizes, in the same order) with the versions the targets returned.
    /// Returns false, changing nothing, if the row is no longer pending: the sweep judged
    /// the mover dead and its copies are garbage, so the mover must give up.
    pub fn record_remote_versions(&self, id: &str, copies: &[RemoteCopy]) -> Result<bool> {
        check_copies(copies, Versions::Written)?;
        self.write(|w| {
            let mut p = w.open_table(REMOTE_PENDING)?;
            let Some(v) = p.get(id)?.map(|v| v.value().to_vec()) else {
                return Ok(false);
            };
            let mut row: RemotePendingRow =
                serde_json::from_slice(&v).map_err(|_| ObjectError::CorruptMeta(id.to_string()))?;
            let same_names = row.copies.len() == copies.len()
                && row.copies.iter().zip(copies).all(|(a, b)| {
                    a.target == b.target
                        && a.object_id == b.object_id
                        && a.sealed_len == b.sealed_len
                });
            if !same_names {
                return Err(ObjectError::InvalidArgument(format!(
                    "remote segment {id}: versions recorded for copies it doesn't have"
                )));
            }
            row.copies = copies.to_vec();
            p.insert(id, json(&row).as_slice())?;
            Ok(true)
        })
    }

    /// The mover gave up on `id` (a failed copy, a refused swap): its copies become remote
    /// garbage. An id no longer pending is left alone (already swapped in, or already
    /// swept). Returns whether it was pending.
    pub fn discard_remote_pending(&self, id: &str, now: u64) -> Result<bool> {
        self.write(|w| Ok(remote_gc::discard_remote_pending_in(w, id, now)?.is_some()))
    }

    /// Replace `bucket/key`'s manifest with `new_refs` (remote, each consumed from
    /// remote pending) iff the object is still slow-class, wholly local, and its manifest
    /// ids are exactly `expected`. Size, etag and last-modified are unchanged: the bytes
    /// are the same. `new_refs` may regroup the bytes but must total the same size.
    pub fn swap_to_remote(
        &self,
        bucket: &str,
        key: &str,
        expected: &[String],
        new_refs: &[SegRef],
        now: u64,
    ) -> Result<SwapOutcome> {
        self.write(|w| {
            let k = obj_key(bucket, key);
            let Some((meta, old)) = current_if(w, &k, expected)? else {
                for r in new_refs {
                    remote_gc::discard_remote_pending_in(w, &r.id, now)?;
                }
                return Ok(SwapOutcome::Changed);
            };
            check_refs(&old, new_refs)?;
            take_remote_pending(w, new_refs)?;
            let displaced = replace_object(w, &k, Some((&meta, new_refs)))?;
            let seq = {
                let mut m = w.open_table(META)?;
                let seq = m
                    .get(SWAP_SEQ)?
                    .map_or(0, |v| v.value())
                    .checked_add(1)
                    .ok_or_else(|| {
                        ObjectError::Io(std::io::Error::other("swap sequence exhausted"))
                    })?;
                m.insert(SWAP_SEQ, seq)?;
                seq
            };
            let mut awaiting = w.open_table(AWAITING_BACKUP)?;
            for s in &displaced {
                awaiting.insert(s.id.as_str(), seq)?;
            }
            drop(awaiting);
            let row = release::MovedRow {
                bucket: bucket.to_string(),
                key: key.to_string(),
                local: displaced,
                remote: new_refs.to_vec(),
            };
            release::record_moved(w, seq, &row)?;
            Ok(SwapOutcome::Swapped)
        })
    }

    /// The sequence number of the last committed swap (0 before any). A backup reads it
    /// before, or in the same read transaction as, its snapshot of the index: every swap
    /// numbered at or below it is then in the snapshot.
    pub fn index_seq(&self) -> Result<u64> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(META)?.get(SWAP_SEQ)?.map_or(0, |v| v.value()))
    }

    /// Up to [`RELEASE_BATCH`] local segments displaced by swaps numbered at or below
    /// `backup_seq` (an [`index_seq`](Self::index_seq) read for a backup now off-host)
    /// become garbage: that backup no longer references them. A swap that committed
    /// after the read has a higher number and is kept. Returns what was retired; fewer
    /// than the batch means none are left. Frees without checking the remote copies: the
    /// server uses [`release_candidates`](Self::release_candidates) and
    /// [`release_swaps`](Self::release_swaps) instead (`release`).
    pub fn release_local_after(&self, backup_seq: u64, now: u64) -> Result<Retired> {
        self.write(|w| {
            let mut awaiting = w.open_table(AWAITING_BACKUP)?;
            let mut due = Vec::new();
            for item in awaiting.iter()? {
                let (id, swapped) = item?;
                if swapped.value() <= backup_seq {
                    due.push(id.value().to_string());
                    if due.len() == RELEASE_BATCH {
                        break;
                    }
                }
            }
            let mut retired = Retired::default();
            for id in &due {
                awaiting.remove(id.as_str())?;
                retire_local(w, id, now, &mut retired)?;
            }
            drop(awaiting);
            release::forget_moved_through(w, backup_seq)?;
            Ok(retired)
        })
    }

    /// Local segments a move displaced, still awaiting a backup.
    #[cfg(test)]
    pub fn awaiting_backup(&self) -> Result<Vec<String>> {
        let r = self.db.begin_read()?;
        let mut out = Vec::new();
        for item in r.open_table(AWAITING_BACKUP)?.iter()? {
            out.push(item?.0.value().to_string());
        }
        Ok(out)
    }
}

/// The object at `k` with its manifest, if it is still the move the mover copied:
/// slow-class, every segment local, ids exactly `expected`.
fn current_if(
    w: &WriteTransaction,
    k: &[u8],
    expected: &[String],
) -> Result<Option<(ObjectMeta, Vec<SegRef>)>> {
    let Some(meta) = w.open_table(OBJECTS)?.get(k)?.map(|v| v.value().to_vec()) else {
        return Ok(None);
    };
    let Ok(meta) = serde_json::from_slice::<ObjectMeta>(&meta) else {
        return Ok(None);
    };
    let Some(segments) = w
        .open_table(MANIFESTS)?
        .get(k)?
        .and_then(|v| segments_of(v.value()))
    else {
        return Ok(None);
    };
    let same = meta.storage_class == StorageClass::StandardIa
        && segments.iter().all(|s| s.remote.is_none())
        && segments.iter().map(|s| &s.id).eq(expected.iter());
    Ok(same.then_some((meta, segments)))
}

/// A remote manifest must hold the same bytes as the local one it replaces, every segment
/// placed remotely, and no id the old manifest used (the old ids go on living as local
/// segments awaiting a backup).
fn check_refs(old: &[SegRef], new_refs: &[SegRef]) -> Result<()> {
    let bad = |why: &str| Err(ObjectError::InvalidArgument(format!("swap refused: {why}")));
    if new_refs.is_empty() {
        return bad("no segments");
    }
    if new_refs.iter().any(|s| s.remote.is_none()) {
        return bad("a segment has no remote placement");
    }
    // A manifest names exact versions: a read by name alone could be served another one.
    for s in new_refs {
        if let Some(p) = &s.remote {
            check_copies(&p.copies, Versions::Written)?;
        }
    }
    let size = |v: &[SegRef]| v.iter().try_fold(0u64, |a, s| a.checked_add(s.size));
    if size(old) != size(new_refs) {
        return bad("the remote segments hold a different number of bytes");
    }
    let mut ids: Vec<&str> = new_refs.iter().map(|s| s.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != new_refs.len()
        || old
            .iter()
            .any(|s| ids.binary_search(&s.id.as_str()).is_ok())
    {
        return bad("segment ids repeat");
    }
    Ok(())
}

/// Whether copies must already name their versions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Versions {
    /// A pending row, written before the upload that mints the version.
    MayBeUnwritten,
    /// Recorded after the upload, and what a manifest references.
    Written,
}

fn check_copies(copies: &[RemoteCopy], versions: Versions) -> Result<()> {
    let mut targets: Vec<&str> = copies.iter().map(|c| c.target.as_str()).collect();
    targets.sort_unstable();
    targets.dedup();
    let blank = copies.iter().any(|c| {
        c.target.is_empty()
            || c.object_id.is_empty()
            || (versions == Versions::Written && c.version_id.is_empty())
    });
    if copies.is_empty() || blank || targets.len() != copies.len() {
        return Err(ObjectError::InvalidArgument(
            "remote copies must be non-empty, named (target, object, and once written \
             version), and at distinct targets"
                .into(),
        ));
    }
    Ok(())
}

/// Consume the remote pending rows of `refs`, each of which must describe exactly the
/// copies the row recorded: a copy written but left out of the manifest would be bytes
/// nothing references and nothing deletes. A row that is gone means the sweep judged the
/// mover dead and may be deleting the copies: refuse rather than reference them.
fn take_remote_pending(w: &WriteTransaction, refs: &[SegRef]) -> Result<()> {
    let mut p = w.open_table(REMOTE_PENDING)?;
    for r in refs {
        let row = p
            .remove(r.id.as_str())?
            .and_then(|v| serde_json::from_slice::<RemotePendingRow>(v.value()).ok());
        let Some(row) = row else {
            return Err(ObjectError::Io(std::io::Error::other(format!(
                "remote segment {} is no longer pending",
                r.id
            ))));
        };
        let placed = r.remote.as_ref().map(|p| p.copies.as_slice());
        if row.size != r.size || placed != Some(row.copies.as_slice()) {
            return Err(ObjectError::InvalidArgument(format!(
                "swap refused: segment {} does not match its pending record",
                r.id
            )));
        }
    }
    Ok(())
}
