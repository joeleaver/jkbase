//! [`ReadTxn`]: read a table through either kind of redb transaction, so a helper that only reads
//! serves a write path (inside its txn) and a read path (on a read txn, never queuing for the
//! store's single writer) alike.
//!
//! And [`Db`], through which alone the store writes.

use anyhow::Result;
use jkbase_pace::priority::Normal;
use redb::{
    Database, Key, ReadTransaction, ReadableTable, TableDefinition, Value, WriteTransaction,
};
use std::ops::Deref;

/// The store's database. It has one writer lock, which a wake needs too, so whoever writes does so at
/// normal priority, from before it asks for the lock until it has let go: a commit of the backup
/// job, whose threads run at the lowest, would hold up everybody ([`jkbase_pace::priority`]).
/// Nothing here hands out the [`Database`] itself, so no write can miss that.
pub(super) struct Db(Database);

impl Db {
    pub(super) fn new(db: Database) -> Self {
        Self(db)
    }

    pub(super) fn begin_read(&self) -> Result<ReadTransaction> {
        Ok(self.0.begin_read()?)
    }

    pub(super) fn begin_write(&self) -> Result<WriteTxn> {
        let normal = Normal::enter();
        Ok(WriteTxn {
            txn: self.0.begin_write()?,
            _normal: normal,
        })
    }

    #[cfg(test)]
    pub(super) fn raw(&self) -> &Database {
        &self.0
    }
}

/// A write transaction, aborted if dropped, and its thread's priority meanwhile.
pub(super) struct WriteTxn {
    // Before the priority: fields drop in this order, and an abort is under the lock too.
    txn: WriteTransaction,
    _normal: Normal,
}

impl WriteTxn {
    pub(super) fn commit(self) -> Result<()> {
        Ok(self.txn.commit()?)
    }

    pub(super) fn abort(self) -> Result<()> {
        Ok(self.txn.abort()?)
    }
}

impl Deref for WriteTxn {
    type Target = WriteTransaction;

    fn deref(&self) -> &WriteTransaction {
        &self.txn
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

impl ReadTxn for redb::ReadTransaction {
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
        self.txn.read_table(def)
    }
}
