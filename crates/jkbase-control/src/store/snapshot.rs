//! [`Store::snapshot_to`]: a consistent copy of the whole control store, for the off-host
//! control-store backup (docs/cold-storage-tier-design.md, "What is backed up").
//!
//! redb holds an exclusive lock on its file, so no other process can read it: the copy is
//! made here, in process, from ONE read transaction (so it is one instant of the store, never a
//! mix of before and after a write) into a fresh redb file.
//!
//! **Nothing is silently left out** (P0-SNAP-1). Every table is copied typed, from the lists in
//! `tables`; a store holding a table those lists don't know, or any multimap table, refuses to
//! snapshot. A backup that quietly lacks a table (wrapped data keys, the catalogue) is worse
//! than a failed one: the failure is logged and retried, the gap is found only at restore.

use super::*;
use redb::{MultimapTableHandle, ReadableTableMetadata, TableError, TableHandle};
use std::collections::HashSet;
use std::os::unix::fs::OpenOptionsExt;

/// The copy's page cache: redb's default is 1 GiB, and a copy is written once, front to back.
const CACHE_BYTES: usize = 16 * 1024 * 1024;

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
            let _ = std::fs::remove_file(p);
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

impl Store {
    /// Copy the whole store, as of one read transaction, into a new redb file at `dst` (mode
    /// 0600: it holds every secret the store does). Never overwrites: an existing `dst` is an
    /// error. On any failure the partial file is removed.
    pub fn snapshot_to(&self, dst: &Path) -> Result<()> {
        let src = self.db.begin_read()?;
        let known: HashSet<&str> = BYTES_TABLES
            .iter()
            .map(|d| d.name())
            .chain(U64_TABLES.iter().map(|d| d.name()))
            .collect();
        for t in src.list_tables()? {
            if !known.contains(t.name()) {
                anyhow::bail!(
                    "control store has table {:?} that snapshot_to doesn't copy; add it to tables.rs",
                    t.name()
                );
            }
        }
        if let Some(t) = src.list_multimap_tables()?.next() {
            anyhow::bail!(
                "control store has multimap table {:?} that snapshot_to doesn't copy",
                t.name()
            );
        }

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dst)
            .with_context(|| format!("creating snapshot {}", dst.display()))?;
        let partial = Partial(Some(dst));
        let out = Database::builder()
            .set_cache_size(CACHE_BYTES)
            .create_file(file)
            .context("initializing snapshot database")?;
        let txn = out.begin_write()?;
        for def in BYTES_TABLES {
            let table = match src.open_table(*def) {
                Ok(t) => t,
                Err(TableError::TableDoesNotExist(_)) => continue,
                Err(e) => return Err(e.into()),
            };
            let mut copy = txn.open_table(*def)?;
            for entry in table.iter()? {
                let (k, v) = entry?;
                copy.insert(k.value(), v.value())?;
            }
            same_rows(def.name(), copy.len()?, table.len()?)?;
        }
        for def in U64_TABLES {
            let table = match src.open_table(*def) {
                Ok(t) => t,
                Err(TableError::TableDoesNotExist(_)) => continue,
                Err(e) => return Err(e.into()),
            };
            let mut copy = txn.open_table(*def)?;
            for entry in table.iter()? {
                let (k, v) = entry?;
                copy.insert(k.value(), v.value())?;
            }
            same_rows(def.name(), copy.len()?, table.len()?)?;
        }
        txn.commit()?;
        drop(out);
        partial.keep();
        Ok(())
    }
}
