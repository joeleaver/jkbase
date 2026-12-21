//! The segment lifecycle: pending → referenced → garbage → forgotten.

use super::*;

impl Index {
    /// Record `ids` as being written. Must commit before any byte of them exists.
    pub fn add_pending(&self, ids: &[String], now: u64) -> Result<()> {
        self.write(|w| {
            let mut p = w.open_table(PENDING)?;
            for id in ids {
                p.insert(id.as_str(), now)?;
            }
            Ok(())
        })
    }

    /// Give up on pending segments whose write failed or whose commit was refused: they
    /// become garbage (nothing ever referenced them). An id no longer pending is left
    /// alone — a request cancelled mid-commit releases its segment AFTER the commit that
    /// referenced it landed, and must not make a live segment garbage. Returns the ids
    /// it retired — the only ones the caller may delete.
    pub fn discard_pending(&self, ids: &[String], now: u64) -> Result<Retired> {
        self.write(|w| {
            let mut p = w.open_table(PENDING)?;
            let mut retired = Retired::default();
            for id in ids {
                if p.remove(id.as_str())?.is_some() {
                    retire_local(w, id, now, &mut retired)?;
                }
            }
            Ok(retired)
        })
    }

    /// Claim up to `limit` segments whose bytes may be deleted: garbage, after first
    /// retiring pending ids old enough that their writer is certainly dead. Retiring them
    /// happens in this transaction, BEFORE any byte is deleted, so a writer that turns
    /// out to be alive after all fails its commit in `take_pending` instead of
    /// referencing a segment being deleted under it.
    pub fn claim_due(&self, now: u64, limit: usize) -> Result<Vec<String>> {
        self.write(|w| {
            let mut p = w.open_table(PENDING)?;
            let mut stale = Vec::new();
            for item in p.iter()? {
                let (id, since) = item?;
                if since.value().saturating_add(PENDING_ORPHAN_AGE) <= now {
                    stale.push(id.value().to_string());
                }
            }
            let mut g = w.open_table(GARBAGE)?;
            for id in &stale {
                p.remove(id.as_str())?;
                g.insert(id.as_str(), now)?;
            }
            let mut out = Vec::new();
            for item in g.iter()?.take(limit) {
                out.push(item?.0.value().to_string());
            }
            Ok(out)
        })
    }

    /// Drop the bookkeeping for garbage whose bytes are gone.
    pub fn forget_segments(&self, ids: &[String]) -> Result<()> {
        self.write(|w| {
            let mut g = w.open_table(GARBAGE)?;
            for id in ids {
                g.remove(id.as_str())?;
            }
            Ok(())
        })
    }
}

/// Retire the segments of a manifest that just stopped being live, each by its tier: a
/// local one to `garbage` (its bytes deletable at once), a remote one to `remote_garbage`
/// with what the server needs to delete every copy and bill an early delete.
pub(super) fn retire_segments(
    w: &WriteTransaction,
    segments: &[SegRef],
    now: u64,
    out: &mut Retired,
) -> Result<()> {
    for s in segments {
        match &s.remote {
            None => retire_local(w, &s.id, now, out)?,
            Some(p) => {
                let g = RemoteGarbage {
                    id: s.id.clone(),
                    size: s.size,
                    written: p.written,
                    retired: now,
                    never_live: false,
                    copies: p.copies.clone(),
                };
                remote_gc::add_remote_garbage(w, &g)?;
                out.remote.push(g);
            }
        }
    }
    Ok(())
}

pub(super) fn retire_local(
    w: &WriteTransaction,
    id: &str,
    now: u64,
    out: &mut Retired,
) -> Result<()> {
    w.open_table(GARBAGE)?.insert(id, now)?;
    out.local.push(id.to_string());
    Ok(())
}
