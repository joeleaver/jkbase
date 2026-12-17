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
            let mut g = w.open_table(GARBAGE)?;
            let mut retired = Vec::new();
            for id in ids {
                if p.remove(id.as_str())?.is_some() {
                    g.insert(id.as_str(), now)?;
                    retired.push(id.clone());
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

pub(super) fn retire_manifest(
    w: &WriteTransaction,
    manifest: &[u8],
    now: u64,
    out: &mut Retired,
) -> Result<()> {
    let Ok(segments) = serde_json::from_slice::<Vec<SegRef>>(manifest) else {
        return Ok(()); // unreadable manifest: nothing we can name to reclaim
    };
    let mut g = w.open_table(GARBAGE)?;
    for s in segments {
        g.insert(s.id.as_str(), now)?;
        out.push(s.id);
    }
    Ok(())
}
