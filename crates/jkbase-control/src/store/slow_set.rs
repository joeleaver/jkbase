//! Each project's committed slow set: which (bucket, key) writes go to the slow storage tier.
//! The deploy's commit point writes it (`api::activation`), a refused deploy's undo puts the
//! previous one back, and a rollback or a schema push leaves it alone — so it moves only when a
//! deploy commits.

use super::*;
use jkbase_common::config::SlowSet;

/// A project's slow-set row exactly as stored (`None`: no row), captured before a deploy so its
/// undo can put back what was there even when that no longer decodes ([`Store::project_slow_set`]
/// refuses such a row; a deploy must still be able to replace it, and to undo itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlowSetRow(Option<Vec<u8>>);

impl Store {
    /// The project's committed slow set; empty when it has none. The object-store front reads
    /// this to route each write ([`SlowSet::is_slow`]). A stored row that no longer decodes or
    /// validates is an error, never "nothing slow": a silent fallback would move a tenant's
    /// slow writes onto local disk and the standard quota without anyone noticing.
    pub fn project_slow_set(&self, project_id: &str) -> Result<SlowSet> {
        match self.project_slow_set_row(project_id)?.0 {
            Some(v) => SlowSet::from_sidecar(&v)
                .with_context(|| format!("stored slow set of {project_id}")),
            None => Ok(SlowSet::default()),
        }
    }

    /// The project's slow-set row as stored, undecoded: what a deploy's undo restores.
    pub fn project_slow_set_row(&self, project_id: &str) -> Result<SlowSetRow> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SLOW_SETS)?;
        Ok(SlowSetRow(
            table.get(project_id)?.map(|v| v.value().to_vec()),
        ))
    }

    /// Replace the project's committed slow set. An empty set removes the row.
    pub fn set_project_slow_set(&self, project_id: &str, set: &SlowSet) -> Result<()> {
        let row = (!set.is_empty())
            .then(|| serde_json::to_vec(set))
            .transpose()?;
        self.put_slow_set_row(project_id, row.as_deref())
    }

    /// Put back a row captured by [`Self::project_slow_set_row`], byte for byte.
    pub fn restore_project_slow_set_row(&self, project_id: &str, row: &SlowSetRow) -> Result<()> {
        self.put_slow_set_row(project_id, row.0.as_deref())
    }

    fn put_slow_set_row(&self, project_id: &str, row: Option<&[u8]>) -> Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        if self
            .slow_set_write_fault
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("injected slow-set write failure");
        }
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(SLOW_SETS)?;
            match row {
                Some(bytes) => {
                    table.insert(project_id, bytes)?;
                }
                None => {
                    table.remove(project_id)?;
                }
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Drop the project's slow set (teardown), so a recreated slug starts with none.
    pub fn delete_project_slow_set(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(SLOW_SETS)?;
            table.remove(project_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    /// Test-only: while `on`, every slow-set write (set or restore) fails.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_slow_set_writes(&self, on: bool) {
        self.slow_set_write_fault
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test-only: plant a raw slow-set row (e.g. one that no longer decodes).
    #[cfg(any(test, feature = "test-support"))]
    pub fn plant_slow_set_row(&self, project_id: &str, bytes: &[u8]) -> Result<()> {
        self.put_slow_set_row(project_id, Some(bytes))
    }
}
