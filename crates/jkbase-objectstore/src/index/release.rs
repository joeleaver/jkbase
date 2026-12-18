//! Releasing a moved object's local segments, and taking them back. A host may run with ONE
//! remote copy (2026-12-18), so the local segments a swap displaced are the only other copy
//! of those bytes until they are freed. Two rules follow:
//!
//! - **Check before freeing.** Each swap records what it replaced with what (`moved`). The
//!   server lists the swaps a confirmed backup covers ([`Index::release_candidates`]),
//!   checks every remote copy still exists at its provider, and frees only the swaps it
//!   checked ([`Index::release_swaps`]).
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
    /// The remote segments the swap installed. Empty for a swap recorded before `moved`
    /// existed: there is nothing to check, so the caller must not free it.
    pub remote: Vec<SegRef>,
}

pub(super) fn record_moved(w: &WriteTransaction, seq: u64, row: &MovedRow) -> Result<()> {
    w.open_table(MOVED)?.insert(seq, json(row).as_slice())?;
    Ok(())
}

/// Drop `moved` rows numbered at or below `seq` that no longer have a local segment awaiting.
pub(super) fn forget_moved_through(w: &WriteTransaction, seq: u64) -> Result<()> {
    let waiting: std::collections::BTreeSet<u64> = w
        .open_table(AWAITING_BACKUP)?
        .iter()?
        .map(|i| i.map(|(_, s)| s.value()))
        .collect::<std::result::Result<_, _>>()?;
    w.open_table(MOVED)?
        .retain(|s, _| s > seq || waiting.contains(&s))?;
    Ok(())
}

fn moved_row(v: &[u8]) -> Option<MovedRow> {
    serde_json::from_slice(v).ok()
}

impl Index {
    /// Up to `limit` swaps numbered at or below `backup_seq` with local segments still
    /// awaiting release, oldest first.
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
        seqs.truncate(limit);
        let moved = r.open_table(MOVED)?;
        let mut out = Vec::with_capacity(seqs.len());
        for seq in seqs {
            let remote = moved
                .get(seq)?
                .and_then(|v| moved_row(v.value()))
                .map(|m| m.remote)
                .unwrap_or_default();
            out.push(ReleaseCandidate { seq, remote });
        }
        Ok(out)
    }

    /// Free the local segments of the swaps `seqs` (each at or below `backup_seq`, whose
    /// remote copies the caller has just checked). A swap whose segments were taken back
    /// meanwhile has none left awaiting and frees nothing.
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
            let mut moved = w.open_table(MOVED)?;
            for s in &seqs {
                moved.remove(*s)?;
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
            let found = {
                let moved = w.open_table(MOVED)?;
                let mut found = None;
                for item in moved.iter()? {
                    let (seq, v) = item?;
                    if let Some(m) = moved_row(v.value())
                        && m.remote.iter().any(|s| s.id == remote_id)
                    {
                        found = Some((seq.value(), m));
                        break;
                    }
                }
                found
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
            let k = obj_key(&m.bucket, &m.key);
            let current = w
                .open_table(MANIFESTS)?
                .get(k.as_slice())?
                .and_then(|v| segments_of(v.value()));
            let reads_it = current
                .as_ref()
                .is_some_and(|c| c.iter().map(|s| &s.id).eq(m.remote.iter().map(|s| &s.id)));
            if !reads_it {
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
            w.open_table(MOVED)?.remove(seq)?;
            let mut retired = Retired::default();
            retire_segments(w, &displaced, now, &mut retired)?;
            Ok((RestoreOutcome::Restored, retired))
        })
    }
}
