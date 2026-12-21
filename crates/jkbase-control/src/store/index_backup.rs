//! The highest object-index sequence the keeper confirmed off-host, per project. The slow tier
//! reads it to know which index versions a restore can rely on; the keeper's report writes it.
//!
//! Only ever raised: reports can arrive late or twice, and a stale one must never make the
//! slow tier believe less is safe than was already confirmed — nor, by going backwards, let a
//! later report be read as a rollback. Deleted with the project, so a recreated slug starts
//! with nothing confirmed.

use super::*;

/// [`Store::record_index_backup_confirmed`] inside `txn`: a verdict confirms in its own
/// transaction.
pub(super) fn confirm_in(txn: &redb::WriteTransaction, project_id: &str, seq: u64) -> Result<u64> {
    let mut table = txn.open_table(INDEX_BACKUP_CONFIRMED)?;
    let current = table.get(project_id)?.map(|v| v.value());
    let next = current.map_or(seq, |c| c.max(seq));
    if current != Some(next) {
        table.insert(project_id, next)?;
    }
    Ok(next)
}

impl Store {
    /// The confirmed index sequence of `project_id`, or `None` if none was ever confirmed.
    pub fn confirmed_index_seq(&self, project_id: &str) -> Result<Option<u64>> {
        let txn = self.db.begin_read()?;
        Ok(txn
            .open_table(INDEX_BACKUP_CONFIRMED)?
            .get(project_id)?
            .map(|v| v.value()))
    }

    /// Record that index sequence `seq` of `project_id` is confirmed off-host. Keeps the larger
    /// of `seq` and what is stored; returns the value now stored.
    pub fn record_index_backup_confirmed(&self, project_id: &str, seq: u64) -> Result<u64> {
        let txn = self.db.begin_write()?;
        let stored = confirm_in(&txn, project_id, seq)?;
        txn.commit()?;
        Ok(stored)
    }

    /// Forget `project_id`'s confirmation (project teardown). Idempotent.
    pub fn delete_index_backup_confirmed(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(INDEX_BACKUP_CONFIRMED)?.remove(project_id)?;
        txn.commit()?;
        Ok(())
    }
}
