//! Each project's committed slow set: which (bucket, key) writes go to the slow storage tier.
//! The deploy's commit point writes it (`api::activation`), a refused deploy's undo puts the
//! previous one back, and a rollback leaves it alone — so it moves only when a deploy commits.

use super::*;
use jkbase_common::config::SlowSet;

impl Store {
    /// The project's committed slow set; empty when it has none. The object-store front reads
    /// this to route each write ([`SlowSet::is_slow`]). A stored row that no longer decodes or
    /// validates is an error, never "nothing slow": a silent fallback would move a tenant's
    /// slow writes onto local disk and the standard quota without anyone noticing.
    pub fn project_slow_set(&self, project_id: &str) -> Result<SlowSet> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SLOW_SETS)?;
        match table.get(project_id)? {
            Some(v) => SlowSet::from_sidecar(v.value())
                .with_context(|| format!("stored slow set of {project_id}")),
            None => Ok(SlowSet::default()),
        }
    }

    /// Replace the project's committed slow set. An empty set removes the row.
    pub fn set_project_slow_set(&self, project_id: &str, set: &SlowSet) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(SLOW_SETS)?;
            if set.is_empty() {
                table.remove(project_id)?;
            } else {
                table.insert(project_id, serde_json::to_vec(set)?.as_slice())?;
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
}
