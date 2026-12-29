//! [`Store::snapshot_to`]: a consistent copy of the whole control store, for the off-host
//! control-store backup (docs/cold-storage-tier-design.md, "What is backed up").
//!
//! redb holds an exclusive lock on its file, so no other process can read it: the copy is
//! made here, in process, from ONE read transaction (so it is one instant of the store, never a
//! mix of before and after a write) into a fresh redb file.
//!
//! **Nothing is silently left out** (P0-SNAP-1). Every table is copied typed, from the lists in
//! `tables`. One those lists don't know, as after going back from a newer server, is copied too,
//! whole, if it is of one of the two shapes all of ours have: else an older server would make no
//! backups. Any other shape, or a multimap table, refuses the snapshot. A backup that quietly lacks
//! a table (wrapped data keys, the catalogue) is worse than a failed one: the failure is logged and
//! retried, the gap is found only at restore.
//!
//! **Such a copy says so** ([`UNKNOWN_TABLES`]), and only a server that knows all its tables takes
//! it ([`newer_table`]).

use super::*;
use jkbase_pace::scratch::{self, ScratchDb};
use redb::{MultimapTableHandle, ReadableTableMetadata, TableError, TableHandle};

/// The copy's page cache: redb's default is 1 GiB, and a copy is written once, front to back.
const CACHE_BYTES: usize = 16 * 1024 * 1024;

/// In a copy's [`BACKUP_STATE`] only: how many of its tables the server that made it didn't know. A
/// reader from before this mark never looks for it.
pub(super) const UNKNOWN_TABLES: &str = "snapshot_unknown_tables";

/// The tables a server knows.
pub(super) struct Known<'a> {
    pub bytes: &'a [TableDefinition<'static, &'static str, &'static [u8]>],
    pub numbers: &'a [TableDefinition<'static, &'static str, u64>],
}

const OURS: Known<'static> = Known {
    bytes: BYTES_TABLES,
    numbers: U64_TABLES,
};

impl Known<'_> {
    fn has(&self, name: &str) -> bool {
        let mut bytes = self.bytes.iter().map(|d| d.name());
        bytes.any(|n| n == name) || self.numbers.iter().any(|d| d.name() == name)
    }
}

/// The first of `tables` that this version doesn't know by name.
pub(super) fn unknown(mut tables: impl Iterator<Item = impl TableHandle>) -> Option<String> {
    let t = tables.find(|t| !OURS.has(t.name()))?;
    Some(t.name().to_string())
}

/// A table only a newer server can have made: one this version doesn't know, or knows as holding
/// something else. We have no multimap table.
pub(super) fn newer_table(txn: &redb::ReadTransaction) -> Result<Option<String>> {
    if let Some(name) = unknown(txn.list_tables()?) {
        return Ok(Some(name));
    }
    if let Some(t) = txn.list_multimap_tables()?.next() {
        return Ok(Some(t.name().to_string()));
    }
    let bytes = BYTES_TABLES.iter().map(|d| (d.name(), opens(txn, *d)));
    let numbers = U64_TABLES.iter().map(|d| (d.name(), opens(txn, *d)));
    for (name, opened) in bytes.chain(numbers) {
        match opened {
            Err(e) if is_other_type(&e) => return Ok(Some(name.to_string())),
            r => r?,
        }
    }
    Ok(None)
}

/// Whether `def` is what the store has under that name, if it has any.
fn opens<V: redb::Value + 'static>(
    txn: &redb::ReadTransaction,
    def: TableDefinition<&'static str, V>,
) -> Result<()> {
    match txn.open_table(def) {
        Ok(_) | Err(TableError::TableDoesNotExist(_)) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Why a store with the [`newer_table`] `name` can't be restored here. Not "the version that made
/// it": an older server copies tables it doesn't know.
pub(super) fn needs_newer(name: &str) -> String {
    format!(
        "it has a table {name:?} that this jkbase-server doesn't know, or not in this form: use a \
         newer one, at least as new as the newest that ever ran on the store the copy was made from"
    )
}

fn is_other_type(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<TableError>(),
        Some(TableError::TableTypeMismatch { .. })
    )
}

/// Removes a half-written snapshot unless [`Partial::keep`] is called.
struct Partial<'a>(Option<&'a Path>);

impl Partial<'_> {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Partial<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.0 {
            let _ = scratch::remove(p);
        }
    }
}

/// Every row of a table reached the copy. Both counts come from one read transaction and a
/// fresh file, so a mismatch is a bug (or a damaged source), and a backup that would quietly
/// lack rows must fail instead (P0-SNAP-1). Checked in release builds too: it costs two reads.
pub(super) fn same_rows(table: &str, copied: u64, source: u64) -> Result<()> {
    anyhow::ensure!(
        copied == source,
        "snapshot of table {table:?} has {copied} rows, the store {source}"
    );
    Ok(())
}

/// Copy a table of `&str → V`, if the store has it.
fn copy_table<V: redb::Value + 'static>(
    src: &redb::ReadTransaction,
    txn: &redb::WriteTransaction,
    name: &str,
) -> Result<()> {
    let def = TableDefinition::<&str, V>::new(name);
    let table = match src.open_table(def) {
        Ok(t) => t,
        Err(TableError::TableDoesNotExist(_)) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut copy = txn.open_table(def)?;
    for entry in table.iter()? {
        let (k, v) = entry?;
        copy.insert(k.value(), v.value())?;
    }
    same_rows(name, copy.len()?, table.len()?)
}

impl Store {
    /// Copy the whole store, as of one read transaction, into a new redb file at `dst` (mode
    /// 0600: it holds every secret the store does). Never overwrites: an existing `dst` is an
    /// error. On any failure the partial file is removed. Not synced: a scratch file, which a crash
    /// throws away ([`jkbase_pace::scratch`]).
    pub fn snapshot_to(&self, dst: &Path) -> Result<()> {
        self.snapshot_by(&OURS, dst)
    }

    /// [`Self::snapshot_to`] by a server that knows the tables `known`: a test's may be older.
    pub(super) fn snapshot_by(&self, known: &Known<'_>, dst: &Path) -> Result<()> {
        let src = self.db.begin_read()?;
        let names = src.list_tables()?.map(|t| t.name().to_string());
        let unknown: Vec<String> = names.filter(|n| !known.has(n)).collect();
        if let Some(t) = src.list_multimap_tables()?.next() {
            anyhow::bail!(
                "control store has multimap table {:?} that snapshot_to can't copy",
                t.name()
            );
        }

        let file =
            scratch::create(dst).with_context(|| format!("creating snapshot {}", dst.display()))?;
        let partial = Partial(Some(dst));
        let out = Database::builder()
            .set_cache_size(CACHE_BYTES)
            .create_with_backend(ScratchDb::new(file)?)
            .context("initializing snapshot database")?;
        let txn = out.begin_write()?;
        let cant = |name: &str| format!("control store has table {name:?} that can't be copied");
        for def in known.bytes {
            copy_table::<&[u8]>(&src, &txn, def.name()).with_context(|| cant(def.name()))?;
        }
        for def in known.numbers {
            copy_table::<u64>(&src, &txn, def.name()).with_context(|| cant(def.name()))?;
        }
        for name in &unknown {
            // The type is redb's to check: opening a table as what it isn't is an error.
            let copied = match copy_table::<&[u8]>(&src, &txn, name) {
                Err(e) if is_other_type(&e) => copy_table::<u64>(&src, &txn, name),
                r => r,
            };
            copied.with_context(|| cant(name))?;
            tracing::warn!(
                table = name,
                "snapshot: copied a table this server doesn't know"
            );
        }
        // After the rows are counted. The store may itself have come from a marked copy.
        let mut state = txn.open_table(BACKUP_STATE)?;
        match unknown.len() {
            0 => state.remove(UNKNOWN_TABLES)?,
            n => state.insert(UNKNOWN_TABLES, n as u64)?,
        };
        drop(state);
        txn.commit()?;
        drop(out);
        partial.keep();
        Ok(())
    }
}
