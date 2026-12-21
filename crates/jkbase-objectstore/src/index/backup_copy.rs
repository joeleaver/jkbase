//! What the server's index copies need of the engine beyond the copy itself
//! ([`Index::backup_snapshot`]): the sealed part lists they name, whether anything changed
//! since the last copy, and reading a copy's parts back a page at a time.
//!
//! - **A part list is immutable once sent.** Its row (`part_lists`) is written once, in the
//!   same transaction that points its members' `segment_sent` rows at it, and only after its
//!   upload returned: a list the engine names is always at the provider as sent. A later copy
//!   names it again rather than resending what didn't change; once too few of its entries are
//!   still live the server writes their parts into a new list and forgets the old row.
//! - **A `list` naming no row lists nothing.** Forgetting a list (compacted, or found missing
//!   at the provider) is one row's removal, never a scan of every segment: its members read
//!   as unlisted and go into the next list written. A restored root starts with no rows
//!   (`part_lists` is emptied in a copy), so it relists everything once.
//! - **Members are matched by file id.** A segment whose `segment_sent` row was rewritten
//!   since the copy was taken (sent again as another file) or removed (its version unnamed)
//!   keeps out of the list: a list's row never points a segment at another file's entry.
//! - **Parts are read from the copy, not held.** At a million objects the parts a copy names
//!   are hundreds of MiB; [`BackupCopyReader`] pages them from the copy file itself.

use super::backup::{COPY_SEQ, SegmentSentRow};
use super::*;
use crate::store::{SentSegment, ViewPart};

/// `meta` key: the [`COPY_SEQ`] of the last copy that reached the provider. Never copied: a
/// restored root's first copy always goes.
pub(super) const COPIED_SEQ: &str = "backup.copied_seq";

/// One sealed part list, as its row keeps it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PartListRow {
    /// The list's own file, as for a part: what a record names it by.
    pub sent: SentSegment,
    /// Entries it holds: with the live count, whether it is worth naming again.
    pub entries: u64,
}

fn corrupt(what: &str) -> ObjectError {
    ObjectError::CorruptMeta(format!("part list {what}"))
}

impl Index {
    /// `(copy seq, the one the last off-host copy held)`. O(1).
    pub fn backup_copy_seq(&self) -> Result<(u64, Option<u64>)> {
        let r = self.db.begin_read()?;
        let m = r.open_table(META)?;
        let seq = m.get(COPY_SEQ)?.map_or(0, |v| v.value());
        Ok((seq, m.get(COPIED_SEQ)?.map(|v| v.value())))
    }

    /// A copy holding copy seq `seq` reached the provider. Only ever raised: a late report of
    /// an older copy can't make a later change look copied.
    pub fn record_backup_copied(&self, seq: u64) -> Result<()> {
        self.write(|w| {
            let mut m = w.open_table(META)?;
            if m.get(COPIED_SEQ)?.is_none_or(|v| v.value() < seq) {
                m.insert(COPIED_SEQ, seq)?;
            }
            Ok(())
        })
    }

    /// Every part list row, by list file id. A row that doesn't parse is refused: naming a
    /// guess would ship a record the keeper calls bad.
    pub fn part_lists(&self) -> Result<Vec<(String, PartListRow)>> {
        let r = self.db.begin_read()?;
        let mut out = Vec::new();
        for item in r.open_table(PART_LISTS)?.iter()? {
            let (k, v) = item?;
            let row = serde_json::from_slice(v.value()).map_err(|_| corrupt(k.value()))?;
            out.push((k.value().to_string(), row));
        }
        Ok(out)
    }

    /// Record sent part list `row` and point each of `members`, `(segment, file id)`, at
    /// it, in one transaction. A member whose sent row is gone or holds another file is left
    /// out (module docs). Returns how many were pointed at it. A list id already recorded is
    /// refused: lists are immutable, and ids are fresh per send.
    pub fn record_part_list(&self, row: &PartListRow, members: &[(String, String)]) -> Result<u64> {
        self.write(|w| {
            let id = row.sent.file_id.as_str();
            let mut lists = w.open_table(PART_LISTS)?;
            if lists.get(id)?.is_some() {
                return Err(ObjectError::InvalidArgument(format!(
                    "part list {id} is already recorded"
                )));
            }
            lists.insert(id, json(row).as_slice())?;
            let mut seg_sent = w.open_table(SEGMENT_SENT)?;
            let mut pointed = 0;
            for (seg, file_id) in members {
                let Some(mut sent) = seg_sent
                    .get(seg.as_str())?
                    .and_then(|v| serde_json::from_slice::<SegmentSentRow>(v.value()).ok())
                else {
                    continue;
                };
                if sent.sent.file_id != *file_id {
                    continue;
                }
                sent.sent.list = Some(id.to_string());
                seg_sent.insert(seg.as_str(), json(&sent).as_slice())?;
                pointed += 1;
            }
            Ok(pointed)
        })
    }

    /// Forget part lists `ids`: their members read as unlisted from now on. Idempotent.
    pub fn forget_part_lists(&self, ids: &[String]) -> Result<()> {
        self.write(|w| {
            let mut lists = w.open_table(PART_LISTS)?;
            for id in ids {
                lists.remove(id.as_str())?;
            }
            Ok(())
        })
    }
}

/// Reads the parts an index copy names from the copy file itself, a page at a time, so no
/// caller holds them all. For the copy's maker only: the file is one this engine wrote
/// ([`Index::backup_snapshot`]); opening it does write redb's own header flags, so read it
/// before sealing it, never after.
pub struct BackupCopyReader {
    db: Database,
}

impl BackupCopyReader {
    /// Open the copy at `path`; never creates one.
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            db: Database::open(path)?,
        })
    }

    /// Up to `limit` parts after segment `after`, in segment-id order. A row that doesn't
    /// parse refuses: the copy was checked when it was written, so it is damaged.
    pub fn parts(&self, after: Option<&str>, limit: usize) -> Result<Vec<ViewPart>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(SEGMENT_SENT)?;
        let range = match after {
            Some(a) => {
                t.range::<&str>((std::ops::Bound::Excluded(a), std::ops::Bound::Unbounded))?
            }
            None => t.range::<&str>(..)?,
        };
        let mut out = Vec::with_capacity(limit.min(4096));
        for item in range.take(limit) {
            let (k, v) = item?;
            let row: SegmentSentRow = serde_json::from_slice(v.value())
                .map_err(|_| ObjectError::CorruptMeta(format!("copy segment {}", k.value())))?;
            out.push(ViewPart {
                segment: k.value().to_string(),
                sent: row.sent,
            });
        }
        Ok(out)
    }
}
