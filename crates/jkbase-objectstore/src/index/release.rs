//! Releasing a moved object's local segments, and taking them back. A host may run with ONE
//! remote copy (2026-12-18), so the local segments a swap displaced are the only other copy
//! of those bytes until they are freed. Two rules follow:
//!
//! - **Check before freeing.** Each swap records what it replaced with what (`moved`). The
//!   server lists the swaps a confirmed backup covers ([`Index::release_candidates`]),
//!   checks every remote copy still exists at its provider, and frees only the swaps it
//!   checked ([`Index::release_swaps`]).
//!   A swap whose object was overwritten or deleted since is no copy of anything live: its
//!   remote segments are garbage the drainer may already have deleted, so the candidate says
//!   so ([`ReleaseCandidate::live`]) and is freed without a check once a backup covers it.
//! - **A lost copy brings the local segments back.** If a check finds a copy missing while
//!   the local segments still wait, [`Index::restore_local`] points the object at them again
//!   and queues it to move afresh. Its remote segments become garbage. The local segments
//!   are live again, so nothing frees them.

use super::*;
use crate::store::RestoreOutcome;

/// What one swap replaced: the local segments now awaiting release, and the remote ones
/// the object reads from.
#[derive(Serialize, Deserialize)]
pub(super) struct MovedRow {
    pub(super) bucket: String,
    pub(super) key: String,
    pub(super) local: Vec<SegRef>,
    pub(super) remote: Vec<SegRef>,
}

/// A swap whose local segments a confirmed backup no longer needs, and the remote
/// segments to check before they are freed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseCandidate {
    /// The swap's sequence number, passed back to [`release_swaps`](Index::release_swaps).
    pub seq: u64,
    /// The remote segments the swap installed.
    pub remote: Vec<SegRef>,
    /// Whether the object still reads from `remote`. Once a customer overwrote or deleted it,
    /// the local segments are no copy of anything live: the remote segments are garbage (and
    /// may already be deleted at the provider), so there is nothing to check, and the caller
    /// frees them as soon as the backup covers the swap. Never true again once false: remote
    /// ids are never reused, and a restore points an object at local segments only.
    pub live: bool,
}

pub(super) fn record_moved(w: &WriteTransaction, seq: u64, row: &MovedRow) -> Result<()> {
    w.open_table(MOVED)?.insert(seq, json(row).as_slice())?;
    let mut by = w.open_table(MOVED_BY_REMOTE)?;
    for s in &row.remote {
        by.insert(s.id.as_str(), seq)?;
    }
    Ok(())
}

/// Drop `moved` row `seq` and its entries in `moved_by_remote`.
fn remove_moved(w: &WriteTransaction, seq: u64) -> Result<()> {
    let Some(row) = w
        .open_table(MOVED)?
        .remove(seq)?
        .map(|v| v.value().to_vec())
    else {
        return Ok(());
    };
    // A row we can't read names no remote ids we could unindex; ours are always JSON.
    if let Some(m) = moved_row(&row) {
        let mut by = w.open_table(MOVED_BY_REMOTE)?;
        for s in &m.remote {
            by.remove(s.id.as_str())?;
        }
    }
    Ok(())
}

/// Drop `moved` rows numbered at or below `seq` that no longer have a local segment awaiting.
pub(super) fn forget_moved_through(w: &WriteTransaction, seq: u64) -> Result<()> {
    let waiting: std::collections::BTreeSet<u64> = w
        .open_table(AWAITING_BACKUP)?
        .iter()?
        .map(|i| i.map(|(_, s)| s.value()))
        .collect::<std::result::Result<_, _>>()?;
    let gone: Vec<u64> = w
        .open_table(MOVED)?
        .range(..=seq)?
        .map(|i| i.map(|(s, _)| s.value()))
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|s| !waiting.contains(s))
        .collect();
    for s in gone {
        remove_moved(w, s)?;
    }
    Ok(())
}

fn moved_row(v: &[u8]) -> Option<MovedRow> {
    serde_json::from_slice(v).ok()
}

/// Whether `bucket/key` still reads from the remote segments swap `m` installed.
fn reads_swap(
    manifests: &impl ReadableTable<&'static [u8], &'static [u8]>,
    m: &MovedRow,
) -> Result<bool> {
    let k = obj_key(&m.bucket, &m.key);
    let current = manifests
        .get(k.as_slice())?
        .and_then(|v| segments_of(v.value()));
    Ok(current
        .as_ref()
        .is_some_and(|c| c.iter().map(|s| &s.id).eq(m.remote.iter().map(|s| &s.id))))
}

impl Index {
    /// Up to `limit` swaps numbered at or below `backup_seq` with local segments still
    /// awaiting release, oldest first, each saying whether its object still reads from it. A
    /// swap with no `moved` row (none exist: the table shipped with the mover) can't be
    /// checked, so it is passed over without taking a place in `limit`; only
    /// [`release_local_after`](Self::release_local_after) frees it.
    pub fn release_candidates(
        &self,
        backup_seq: u64,
        limit: usize,
    ) -> Result<Vec<ReleaseCandidate>> {
        let r = self.db.begin_read()?;
        let mut seqs: Vec<u64> = Vec::new();
        for item in r.open_table(AWAITING_BACKUP)?.iter()? {
            let s = item?.1.value();
            if s <= backup_seq {
                seqs.push(s);
            }
        }
        seqs.sort_unstable();
        seqs.dedup();
        let moved = r.open_table(MOVED)?;
        let manifests = r.open_table(MANIFESTS)?;
        let mut out = Vec::with_capacity(seqs.len().min(limit));
        for seq in seqs {
            if out.len() == limit {
                break;
            }
            let Some(m) = moved.get(seq)?.and_then(|v| moved_row(v.value())) else {
                continue;
            };
            let live = reads_swap(&manifests, &m)?;
            out.push(ReleaseCandidate {
                seq,
                remote: m.remote,
                live,
            });
        }
        Ok(out)
    }

    /// Local segments swaps displaced that still await release, and their bytes: on this
    /// host's disk, yet in no live object's total ([`TierUsage`](crate::TierUsage) counts the
    /// remote copies those objects read from now). A swap with no `moved` row has no size on
    /// record; its segments are counted, its bytes aren't.
    pub fn awaiting_release(&self) -> Result<(u64, u64)> {
        let r = self.db.begin_read()?;
        let mut by_seq: std::collections::BTreeMap<u64, Vec<String>> = Default::default();
        for item in r.open_table(AWAITING_BACKUP)?.iter()? {
            let (id, s) = item?;
            by_seq
                .entry(s.value())
                .or_default()
                .push(id.value().to_string());
        }
        let moved = r.open_table(MOVED)?;
        let (mut segments, mut bytes) = (0u64, 0u64);
        for (seq, ids) in by_seq {
            segments += ids.len() as u64;
            if let Some(m) = moved.get(seq)?.and_then(|v| moved_row(v.value())) {
                bytes += m
                    .local
                    .iter()
                    .filter(|s| ids.contains(&s.id))
                    .map(|s| s.size)
                    .sum::<u64>();
            }
        }
        Ok((segments, bytes))
    }

    /// Free the local segments of the swaps `seqs` (each at or below `backup_seq`): ones whose
    /// remote copies the caller has just checked, or whose object no longer reads from them.
    /// A swap whose segments were taken back meanwhile has none left awaiting and frees
    /// nothing.
    pub fn release_swaps(&self, seqs: &[u64], backup_seq: u64, now: u64) -> Result<Retired> {
        let seqs: std::collections::BTreeSet<u64> =
            seqs.iter().copied().filter(|&s| s <= backup_seq).collect();
        self.write(|w| {
            let mut awaiting = w.open_table(AWAITING_BACKUP)?;
            let mut due = Vec::new();
            for item in awaiting.iter()? {
                let (id, s) = item?;
                if seqs.contains(&s.value()) {
                    due.push(id.value().to_string());
                }
            }
            let mut retired = Retired::default();
            for id in &due {
                awaiting.remove(id.as_str())?;
                retire_local(w, id, now, &mut retired)?;
            }
            drop(awaiting);
            for s in &seqs {
                remove_moved(w, *s)?;
            }
            Ok(retired)
        })
    }

    /// Remote segment `remote_id` has lost a copy. If the object it belongs to still reads
    /// from that swap and every local segment the swap displaced still awaits release, point
    /// the object back at them and queue it to move again; the remote segments become
    /// garbage. Otherwise change nothing and say why.
    pub fn restore_local(&self, remote_id: &str, now: u64) -> Result<(RestoreOutcome, Retired)> {
        self.write(|w| {
            let found = match w.open_table(MOVED_BY_REMOTE)?.get(remote_id)? {
                Some(seq) => {
                    let seq = seq.value();
                    w.open_table(MOVED)?
                        .get(seq)?
                        .and_then(|v| moved_row(v.value()))
                        .map(|m| (seq, m))
                }
                None => None,
            };
            let live = w.open_table(REMOTE_LIVE)?.get(remote_id)?.is_some();
            let Some((seq, m)) = found else {
                let outcome = if live {
                    RestoreOutcome::LocalGone
                } else {
                    RestoreOutcome::NotLive
                };
                return Ok((outcome, Retired::default()));
            };
            if !reads_swap(&w.open_table(MANIFESTS)?, &m)? {
                return Ok((RestoreOutcome::NotLive, Retired::default()));
            }
            {
                let awaiting = w.open_table(AWAITING_BACKUP)?;
                for s in &m.local {
                    if awaiting.get(s.id.as_str())?.map(|v| v.value()) != Some(seq) {
                        return Ok((RestoreOutcome::LocalGone, Retired::default()));
                    }
                }
            }
            let k = obj_key(&m.bucket, &m.key);
            let meta = w
                .open_table(OBJECTS)?
                .get(k.as_slice())?
                .and_then(|v| serde_json::from_slice::<ObjectMeta>(v.value()).ok())
                .ok_or_else(|| ObjectError::Io(std::io::Error::other("object row unreadable")))?;
            let displaced = replace_object(w, &k, Some((&meta, &m.local)))?;
            {
                let mut awaiting = w.open_table(AWAITING_BACKUP)?;
                for s in &m.local {
                    awaiting.remove(s.id.as_str())?;
                }
            }
            remove_moved(w, seq)?;
            let mut retired = Retired::default();
            retire_segments(w, &displaced, now, &mut retired)?;
            Ok((RestoreOutcome::Restored, retired))
        })
    }

    /// Drop swap `seq`'s `moved` row, as a swap recorded before the table existed has none.
    #[cfg(test)]
    pub fn forget_moved_row(&self, seq: u64) -> Result<()> {
        self.write(|w| remove_moved(w, seq))
    }
}
