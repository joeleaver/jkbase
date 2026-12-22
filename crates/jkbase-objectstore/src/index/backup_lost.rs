//! A part the provider no longer holds ([`Index::lost_parts`]): the copy's listing check found
//! a file the engine names missing. Nothing names it again on a guess: its version is unnamed
//! and queued, so the sender sends it again under a fresh name and the next copy names that.
//!
//! - **One transaction, idempotent.** Each lost part is matched by `(segment, file id)`: a
//!   segment sent again since (another file) or no longer sent is left alone, so a repeat, or
//!   a stale copy's report, does nothing.
//! - **The counters stay exact.** The named version's share leaves the named counters by the
//!   same [`named_share`] the recount uses, read before any row goes.
//! - **The lost file is not counted again.** It goes to no outbox: there is nothing left at
//!   the provider for the ledger's tail to hold. The version's other files are still there,
//!   locked, so they go to the outbox as any unnaming's do and the sender sends the version
//!   whole. A lost file the tail already counts (a send let go of before the version was
//!   named on a retry) stays there until its lock date: the ledger can't tell a lost file
//!   from one a listing missed, and a counted byte only errs toward refusing a send.
//! - **No list names it.** The list holding it is forgotten, so its other members read as
//!   unlisted and the next nightly copy lists them again, without the lost part.

use super::backup::*;
use super::*;
use crate::store::now_secs;

impl Index {
    /// The provider lost the files of `lost`, `(segment, file id)` pairs (module docs). Returns
    /// how many were still the engine's and are now unnamed.
    pub fn lost_parts(&self, lost: &[(String, String)]) -> Result<u64> {
        self.write(|w| {
            let mut n = 0;
            for (seg, file_id) in lost {
                let Some(row) = segment_sent(w, seg)?.filter(|r| r.sent.file_id == *file_id) else {
                    continue;
                };
                if let Some(list) = &row.sent.list {
                    w.open_table(PART_LISTS)?.remove(list.as_str())?;
                }
                let k = obj_key(&row.owner.bucket, &row.owner.key);
                let named = sent_row(w, &k)?.filter(|s| {
                    s.change == row.owner.change && s.manifest.iter().any(|m| m.id == *seg)
                });
                match named {
                    Some(sent) => unname_lost(w, &k, &sent, seg)?,
                    // Sent for a version not named yet: the sender sends it again when it
                    // gets back to that version.
                    None => {
                        w.open_table(SEGMENT_SENT)?.remove(seg.as_str())?;
                        bump_copy_seq(&mut w.open_table(META)?)?;
                    }
                }
                n += 1;
            }
            Ok(n)
        })
    }
}

/// Unname `k`'s sent version `sent`, whose segment `lost` the provider lost: its share off
/// the counters, `lost`'s row dropped, the rest to the outbox, and the key queued again if
/// its live version may be sent.
fn unname_lost(w: &WriteTransaction, k: &[u8], sent: &SentRow, lost: &str) -> Result<()> {
    let share = named_share(w, &sent.manifest)?;
    move_named(w, share, false)?;
    w.open_table(BACKUP_SENT)?.remove(k)?;
    for s in &sent.manifest {
        if s.id == lost {
            w.open_table(SEGMENT_SENT)?.remove(s.id.as_str())?;
        } else {
            unname_segment(w, &s.id)?;
        }
    }
    let Some(prev) = key_state(w, k)? else {
        return Ok(());
    };
    let meta = w
        .open_table(OBJECTS)?
        .get(k)?
        .and_then(|v| serde_json::from_slice::<ObjectMeta>(v.value()).ok());
    let segments = w
        .open_table(MANIFESTS)?
        .get(k)?
        .and_then(|v| segments_of(v.value()));
    // With no sent row left, the live version is off-host nowhere, since when nobody can say:
    // known from now. It is queued iff the sender takes it at all.
    let mut next = KeyState {
        waiting_unix: waiting_from(prev.waiting_unix, now_secs()),
        ..KeyState::settled(prev.born, prev.change)
    };
    if let (Some(m), Some(s)) = (meta, segments)
        && queueable(&m, &s)
    {
        next.queued_at = Some(prev.queued_at.unwrap_or(prev.change));
        next.queued_bytes = m.size;
    }
    set_state(w, k, Some(prev), Some(next))
}
