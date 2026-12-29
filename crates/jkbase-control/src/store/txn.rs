//! [`ReadTxn`]: read a table through either kind of redb transaction, so a helper that only reads
//! serves a write path (inside its txn) and a read path (on a read txn, never queuing for the
//! store's single writer) alike.
//!
//! And [`Db`], through which alone the store writes.

use anyhow::Result;
use jkbase_pace::blocking::off_the_runtime;
use jkbase_pace::priority::{AtNormal, Normal};
use redb::{
    Database, Key, ReadTransaction, ReadableTable, TableDefinition, Value, WriteTransaction,
};
use std::ops::Deref;

/// The store's database. It has one writer lock, which a wake needs too, so whoever writes does so at
/// normal priority, from before it asks for the lock until it has let go: a commit of the backup
/// job, whose threads run at the lowest, would hold up everybody ([`jkbase_pace::priority`]).
/// Nothing here hands out the [`Database`] itself, so no write can miss that. Reads are in the
/// normal I/O class alone: a commit that writes a page waits for whoever is reading it.
///
/// Both ends of a write wait, for the lock and for the disk, and most writers are tasks of the
/// runtime that serves every visitor: they wait off it ([`jkbase_pace::blocking`]).
pub(super) struct Db(Database);

impl Db {
    pub(super) fn new(db: Database) -> Self {
        Self(db)
    }

    pub(super) fn begin_read(&self) -> Result<LiveRead> {
        let txn = AtNormal::make(Normal::io(), || anyhow::Ok(self.0.begin_read()?))?;
        Ok(LiveRead(txn))
    }

    pub(super) fn begin_write(&self) -> Result<WriteTxn> {
        let begin = || AtNormal::make(Normal::enter(), || anyhow::Ok(self.0.begin_write()?));
        Ok(WriteTxn(off_the_runtime(begin)?))
    }

    #[cfg(test)]
    pub(super) fn raw(&self) -> &Database {
        &self.0
    }
}

/// A write transaction, aborted if dropped, and its thread's priority meanwhile.
pub(super) struct WriteTxn(AtNormal<WriteTransaction>);

impl WriteTxn {
    pub(super) fn commit(self) -> Result<()> {
        Ok(off_the_runtime(|| self.0.end(WriteTransaction::commit))?)
    }

    pub(super) fn abort(self) -> Result<()> {
        Ok(self.0.end(WriteTransaction::abort)?)
    }
}

impl Deref for WriteTxn {
    type Target = WriteTransaction;

    fn deref(&self) -> &WriteTransaction {
        &self.0
    }
}

/// A read transaction, and its thread's I/O class meanwhile.
pub(super) struct LiveRead(AtNormal<ReadTransaction>);

impl Deref for LiveRead {
    type Target = ReadTransaction;

    fn deref(&self) -> &ReadTransaction {
        &self.0
    }
}

pub(super) trait ReadTxn {
    type Table<'a, K: Key + 'static, V: Value + 'static>: ReadableTable<K, V>
    where
        Self: 'a;

    fn read_table<K: Key + 'static, V: Value + 'static>(
        &self,
        def: TableDefinition<K, V>,
    ) -> Result<Self::Table<'_, K, V>>;
}

impl ReadTxn for LiveRead {
    type Table<'a, K: Key + 'static, V: Value + 'static> = redb::ReadOnlyTable<K, V>;

    fn read_table<K: Key + 'static, V: Value + 'static>(
        &self,
        def: TableDefinition<K, V>,
    ) -> Result<Self::Table<'_, K, V>> {
        Ok(self.open_table(def)?)
    }
}

impl ReadTxn for redb::WriteTransaction {
    type Table<'a, K: Key + 'static, V: Value + 'static> = redb::Table<'a, K, V>;

    fn read_table<K: Key + 'static, V: Value + 'static>(
        &self,
        def: TableDefinition<K, V>,
    ) -> Result<Self::Table<'_, K, V>> {
        Ok(self.open_table(def)?)
    }
}

impl ReadTxn for WriteTxn {
    type Table<'a, K: Key + 'static, V: Value + 'static> = redb::Table<'a, K, V>;

    fn read_table<K: Key + 'static, V: Value + 'static>(
        &self,
        def: TableDefinition<K, V>,
    ) -> Result<Self::Table<'_, K, V>> {
        self.0.read_table(def)
    }
}
