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
//!   are hundreds of MiB; [`BackupCopyReader`] pages them from the copy file itself, and
//!   [`PartsByFile`] in file-id order from a scratch file beside it: the order the provider
//!   lists them in, so a copy checks them by listing, a page at a time.

use super::backup::{COPY_SEQ, SegmentSentRow};
use super::*;
use crate::store::{SentSegment, ViewPart};
use jkbase_pace::{ReadLimit, scratch};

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

/// [`Index::backup_copy_seq`], as `m`'s transaction sees it.
pub(super) fn copy_seqs(m: &impl ReadableTable<&'static str, u64>) -> Result<(u64, Option<u64>)> {
    let seq = m.get(COPY_SEQ)?.map_or(0, |v| v.value());
    Ok((seq, m.get(COPIED_SEQ)?.map(|v| v.value())))
}

impl Index {
    /// `(copy seq, the one the last off-host copy held)`. O(1).
    pub fn backup_copy_seq(&self) -> Result<(u64, Option<u64>)> {
        copy_seqs(&self.db.begin_read()?.open_table(META)?)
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

/// Scratch: a copy's parts by file id. Holds nothing of the copy's that isn't in the copy.
const BY_FILE: TableDefinition<&str, &[u8]> = TableDefinition::new("parts_by_file");

/// A copy's parts in file-id order ([`BackupCopyReader::order_by_file`]), in a scratch file
/// the caller removes.
pub struct PartsByFile {
    db: DropAtNormal<Database>,
}

impl PartsByFile {
    /// Open the scratch file at `path` again; never creates one. A copy that waits for its next
    /// turn keeps only the file, not an open database and its cache.
    pub fn open(path: &Path) -> Result<Self> {
        let db = db_builder().create_with_backend(ScratchDb::open(path)?)?;
        Ok(Self {
            db: DropAtNormal::new(db),
        })
    }

    /// The part held by file `file_id`, if the copy names it.
    pub fn get(&self, file_id: &str) -> Result<Option<ViewPart>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(BY_FILE)?;
        t.get(file_id)?
            .map(|v| {
                serde_json::from_slice(v.value())
                    .map_err(|_| ObjectError::CorruptMeta(format!("scratch part {file_id}")))
            })
            .transpose()
    }

    /// Up to `limit` parts after file id `after`, in file-id order.
    pub fn page(&self, after: Option<&str>, limit: usize) -> Result<Vec<ViewPart>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(BY_FILE)?;
        let range = match after {
            Some(a) => {
                t.range::<&str>((std::ops::Bound::Excluded(a), std::ops::Bound::Unbounded))?
            }
            None => t.range::<&str>(..)?,
        };
        let mut out = Vec::with_capacity(limit.min(4096));
        for item in range.take(limit) {
            let (k, v) = item?;
            let part: ViewPart = serde_json::from_slice(v.value())
                .map_err(|_| ObjectError::CorruptMeta(format!("scratch part {}", k.value())))?;
            out.push(part);
        }
        Ok(out)
    }
}

/// Reads the parts an index copy names from the copy file itself, a page at a time, so no
/// caller holds them all. For the copy's maker: the file is one this engine wrote
/// ([`Index::backup_snapshot`]); opening it does write redb's own header flags, so read it
/// before sealing it, never after.
///
/// A hand restore reads a copy it fetched the same way (once [`super::check_backup_copy`] passed
/// it), and a closed root's index: every sent file it knows of, named by its versions or not.
/// So what opening and closing write is synced, unless it was opened as [scratch](Self::open_scratch).
pub struct BackupCopyReader {
    db: DropAtNormal<Database>,
}

impl BackupCopyReader {
    /// Open the copy at `path`; never creates one.
    pub fn open(path: &Path) -> Result<Self> {
        let _normal = Normal::enter();
        Ok(Self::of(once_closed(|| db_builder().open(path))?))
    }

    /// [`open`](Self::open) for the copy's maker, whose file a crash throws away: nothing is synced.
    pub fn open_scratch(path: &Path) -> Result<Self> {
        let db = db_builder().create_with_backend(ScratchDb::open(path)?)?;
        Ok(Self::of(db))
    }

    pub(super) fn of(db: Database) -> Self {
        Self {
            db: DropAtNormal::new(db),
        }
    }

    /// The swap sequence the index holds ([`Index::index_seq`]). Unlike opening the store,
    /// reading it here changes no row and never makes an index of an empty file.
    pub fn index_seq(&self) -> Result<u64> {
        let r = self.db.begin_read()?;
        let seq = r.open_table(META)?.get(super::mover::SWAP_SEQ)?;
        Ok(seq.map_or(0, |v| v.value()))
    }

    /// Write the copy's parts into a new scratch file at `dst`, by file id, leaving out those
    /// whose list is in `skip`; and count, per list any part points at, the parts that do. One
    /// pass, one transaction, reading no faster than `limit`: both files are the caller's own, so
    /// nobody waits for that transaction. A file id named twice is refused: a copy names each file
    /// once.
    pub fn order_by_file(
        &self,
        dst: &Path,
        skip: &std::collections::HashSet<String>,
        limit: &ReadLimit,
    ) -> Result<(PartsByFile, std::collections::HashMap<String, u64>)> {
        let db = new_scratch(scratch::create(dst)?)?;
        let mut live = std::collections::HashMap::new();
        let w = db.begin_write()?;
        {
            let mut by_file = w.open_table(BY_FILE)?;
            let mut after: Option<String> = None;
            loop {
                let page = self.parts(after.as_deref(), 4096)?;
                let Some(last) = page.last() else { break };
                after = Some(last.segment.clone());
                let mut read = 0;
                for p in page {
                    let row = json(&p);
                    read += row.len() as u64;
                    if let Some(l) = &p.sent.list {
                        *live.entry(l.clone()).or_insert(0u64) += 1;
                        if skip.contains(l) {
                            continue;
                        }
                    }
                    let id = p.sent.file_id.clone();
                    if by_file.insert(id.as_str(), row.as_slice())?.is_some() {
                        return Err(ObjectError::CorruptMeta(format!(
                            "copy names file {id} twice"
                        )));
                    }
                }
                limit.take_blocking(read)?;
            }
        }
        w.commit()?;
        let db = DropAtNormal::new(db);
        Ok((PartsByFile { db }, live))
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
