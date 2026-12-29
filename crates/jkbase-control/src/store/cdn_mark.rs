//! Whether this database is still the one the CDN was last run with. A restored copy knows nothing
//! of the zones opened, stopped and given out since it was made, so with one the CDN is held
//! ([`CdnHold`]) until the platform admin has gone through it (docs/cdn-operations.md).
//!
//! **The mark is in two halves:** a random number, the line, and a count of writes to the CDN's
//! records. Both are in the database, and both in a file beside it, which no copy of the database
//! contains and no restore replaces.
//!
//! - A number that never changes couldn't tell a copy from the live database, whose number it has.
//!   So every write counts ([`CdnWrite`]), and a copy taken minutes ago is behind the file. One
//!   that isn't behind lacks nothing about the CDN.
//! - The database is written first, the file right after, one write at a time. **So the database
//!   is ahead by at most one**, after a crash between the two. Whatever else differs is a restore: a
//!   lower count, another line, no file beside a database that has written, a file that can't be
//!   read.
//! - Each hold begins a new line. So a second restore shows as well, of an older copy, a newer one,
//!   or the database that was there before the first.
//! - The file is written in place, always at the same length: that needs no room, so a full disk
//!   doesn't stop it. One that can't be written even so would stay behind and hide a restore. It is
//!   removed then, and nothing new is given out until it is written again ([`CdnHold::Unwritten`]).
//!   A restart before that holds the CDN: what it was behind by can't be told any more.
//! - `restore-control` puts the hold into the database itself. No table is new for this, so an
//!   older server copies the mark along; it writes nothing of the CDN's, so going back and forward
//!   again is no restore.
//!
//! **What it can't see:** database and file put back together, as with the whole disk; and on a
//! machine without a file, a copy from before the CDN was first used. docs/restore-control.md has
//! the step for the first; for the second, zones in use are refused when they are entered. And a
//! crash between the two halves, followed by a restore of a copy that lacks that one write and no
//! other: the file never learned of it. The looks at every zone ([`crate::cdn`]) are what is left
//! for these.

use super::needs::write_bytes;
use super::*;
use std::io::Write;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The file's name in the server's data directory.
pub const CDN_MARK_FILE: &str = "cdn-mark";

const LINE: &str = "cdn_line";
const WRITES: &str = "cdn_writes";
/// Since when it is held, Unix seconds. Absent: it isn't.
const HELD: &str = "cdn_held_since";

/// Whether the CDN's records may be acted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdnHold {
    No,
    /// They are current, but a restore from here on might not be noticed.
    Unwritten(String),
    /// They are from a copy. `line` tells this hold from an earlier one.
    Restored {
        since_unix: u64,
        line: u64,
    },
}

/// The file's half.
pub(super) struct Mark {
    /// Locked for each write to the CDN's records, from before it begins until the file has it.
    file: Mutex<Option<PathBuf>>,
    trouble: Mutex<Option<String>>,
}

impl Default for Mark {
    fn default() -> Self {
        Self {
            file: Default::default(),
            trouble: Mutex::new(Some("no file was named for it".into())),
        }
    }
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Mark {
    /// Make the file say what the database does.
    fn write(&self, file: &Option<PathBuf>, (line, writes): (u64, u64)) {
        let Some(file) = file else { return };
        let done = put(file, format!("{line:016x} {writes:020}\n").as_bytes());
        if let Err(e) = &done {
            tracing::error!("cdn: ALARM: the mark that shows a restore can't be written: {e:#}");
            // Absent it holds the CDN at the next start; behind, it might not.
            let _ = std::fs::remove_file(file);
        }
        *lock(&self.trouble) = done.err().map(|e| format!("{e:#}"));
    }
}

/// Whatever breaks off in the middle leaves the old text, or one that can't be read, which holds
/// the CDN.
fn put(file: &Path, text: &[u8]) -> Result<()> {
    let mut f = match std::fs::OpenOptions::new().write(true).open(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return write_bytes(file, text),
        f => f?,
    };
    f.write_all(text)?;
    // Longer only if it was damaged.
    f.set_len(text.len() as u64)?;
    Ok(f.sync_all()?)
}

/// What the file says; `None` without one.
fn read(file: &Path) -> Result<Option<(u64, u64)>> {
    let text = match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        text => text?,
    };
    let whole = text.strip_suffix('\n').and_then(|t| t.split_once(' '));
    let mark = whole.and_then(|(line, writes)| {
        let line = u64::from_str_radix(line, 16).ok()?;
        Some((line, writes.parse().ok()?))
    });
    mark.map(Some).context("it is damaged")
}

fn read_in(t: &impl ReadableTable<&'static str, u64>) -> Result<(u64, u64)> {
    let get = |key| anyhow::Ok(t.get(key)?.map_or(0, |v| v.value()));
    Ok((get(LINE)?, get(WRITES)?))
}

/// Never 0, which is none.
fn new_line() -> u64 {
    let bytes = auth::generate_secret_bytes();
    let line = bytes[..8].iter().fold(0, |n, b| (n << 8) | u64::from(*b));
    line.max(1)
}

/// One write more. Returns the mark as it is after this.
fn count_in(txn: &redb::WriteTransaction) -> Result<(u64, u64)> {
    let mut t = txn.open_table(BACKUP_STATE)?;
    let (line, writes) = read_in(&t)?;
    let line = if line == 0 { new_line() } else { line };
    let writes = writes.saturating_add(1);
    t.insert(LINE, line)?;
    t.insert(WRITES, writes)?;
    Ok((line, writes))
}

/// Hold the CDN: the records are a copy's. The caller queues the purges.
pub(super) fn hold_in(txn: &redb::WriteTransaction, now: u64) -> Result<()> {
    cdn_budget::outdate_in(txn)?;
    {
        let mut t = txn.open_table(BACKUP_STATE)?;
        t.insert(HELD, now)?;
        t.insert(LINE, new_line())?;
    }
    count_in(txn).map(drop)
}

/// A write to the CDN's records.
pub(super) struct CdnWrite<'a> {
    txn: WriteTxn,
    mark: &'a Mark,
    file: MutexGuard<'a, Option<PathBuf>>,
}

impl CdnWrite<'_> {
    pub(super) fn store(&self) -> &WriteTxn {
        &self.txn
    }

    pub(super) fn commit(self) -> Result<()> {
        let said = count_in(&self.txn)?;
        self.txn.commit()?;
        self.mark.write(&self.file, said);
        Ok(())
    }

    /// Commit what concerns other records alone.
    pub(super) fn commit_uncounted(self) -> Result<()> {
        self.txn.commit()
    }
}

impl Deref for CdnWrite<'_> {
    type Target = redb::WriteTransaction;

    fn deref(&self) -> &redb::WriteTransaction {
        &self.txn
    }
}

impl Store {
    /// Begin a write to the CDN's records. Every one goes through here, or the mark is wrong.
    pub(super) fn cdn_write(&self) -> Result<CdnWrite<'_>> {
        // Before the store's writer, which others need too: nobody waits for the file with it.
        let file = lock(&self.cdn_mark.file);
        Ok(CdnWrite {
            txn: self.db.begin_write()?,
            mark: &self.cdn_mark,
            file,
        })
    }

    /// Compare the database with `file`, beside it, and hold the CDN if it isn't the one the file
    /// was written with. For the server's own store, at start: any other gives out no zone.
    pub fn cdn_use_mark(&self, file: &Path, now: u64) -> Result<()> {
        let mut at = lock(&self.cdn_mark.file);
        *at = Some(file.into());
        let txn = self.db.begin_write()?;
        let (line, writes) = read_in(&txn.open_table(BACKUP_STATE)?)?;
        let restored = match read(file) {
            Ok(None | Some((_, 0))) if writes == 0 => None,
            Ok(None) => Some("there is no mark beside it".to_string()),
            Ok(Some((l, w))) if l == line => match writes.checked_sub(w) {
                Some(0 | 1) => None,
                Some(n) => Some(format!("it is {n} writes ahead of the mark beside it")),
                None => Some(format!("it lacks the last {} writes", w - writes)),
            },
            Ok(Some(_)) => Some("the mark beside it is another database's".into()),
            Err(e) => Some(format!("the mark beside it can't be read: {e:#}")),
        };
        let mut said = (line, writes);
        if let Some(why) = restored {
            // The alarm is the watch's, where there is a CDN.
            tracing::warn!(
                "cdn: the control store was restored from a copy ({why}); the CDN is held"
            );
            // Boot must not fail for one of these, and everything is purged anyway.
            cdn_purges::drop_damaged_in(&txn)?;
            cdn_purges::everything_in(&txn)?;
            hold_in(&txn, now)?;
            said = read_in(&txn.open_table(BACKUP_STATE)?)?;
            txn.commit()?;
        } else if line == 0 {
            said = (new_line(), 0);
            txn.open_table(BACKUP_STATE)?.insert(LINE, said.0)?;
            txn.commit()?;
        }
        self.cdn_mark.write(&at, said);
        Ok(())
    }

    /// Write the file again if that failed.
    pub fn cdn_mend_mark(&self) -> Result<()> {
        if lock(&self.cdn_mark.trouble).is_none() {
            return Ok(());
        }
        let file = lock(&self.cdn_mark.file);
        let said = read_in(&self.db.begin_read()?.open_table(BACKUP_STATE)?)?;
        self.cdn_mark.write(&file, said);
        Ok(())
    }

    pub fn cdn_hold(&self) -> Result<CdnHold> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(BACKUP_STATE)?;
        if let Some(since) = t.get(HELD)? {
            return Ok(CdnHold::Restored {
                since_unix: since.value(),
                line: read_in(&t)?.0,
            });
        }
        let trouble = lock(&self.cdn_mark.trouble).clone();
        Ok(trouble.map_or(CdnHold::No, CdnHold::Unwritten))
    }

    /// The records have been gone through. The caller has looked at every zone.
    pub fn cdn_end_hold(&self) -> Result<()> {
        // Without the file the next restore wouldn't show.
        self.cdn_mend_mark()?;
        if let Some(why) = &*lock(&self.cdn_mark.trouble) {
            anyhow::bail!("the mark beside the control store can't be written: {why}");
        }
        let txn = self.cdn_write()?;
        txn.open_table(BACKUP_STATE)?.remove(HELD)?;
        txn.commit()
    }
}
