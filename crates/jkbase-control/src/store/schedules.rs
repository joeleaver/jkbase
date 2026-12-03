//! Scheduled (cron) function invocations.

use super::*;

/// A registered cron schedule for one WASM function. The host scheduler reads
/// these as the single source of truth and fires due functions, advancing
/// `last_run` after each successful invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRecord {
    pub project_id: String,
    pub function: String,
    /// 5-field UNIX cron, e.g. "*/5 * * * *".
    pub cron: String,
    /// Epoch secs of the last fired occurrence; `None` = never run.
    pub last_run: Option<u64>,
}

impl Store {
    // -- Schedules --

    fn schedule_key(project_id: &str, function: &str) -> String {
        format!("{project_id}:{function}")
    }

    pub fn save_schedule(&self, rec: &ScheduleRecord) -> Result<()> {
        let key = Self::schedule_key(&rec.project_id, &rec.function);
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(SCHEDULES)?;
            let data = serde_json::to_vec(rec)?;
            table.insert(key.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Every schedule across all projects (the scheduler loop reads this each tick).
    pub fn list_schedules(&self) -> Result<Vec<ScheduleRecord>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SCHEDULES)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (_k, v) = entry?;
            out.push(serde_json::from_slice::<ScheduleRecord>(v.value())?);
        }
        Ok(out)
    }

    pub fn list_schedules_for_project(&self, project_id: &str) -> Result<Vec<ScheduleRecord>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SCHEDULES)?;
        let prefix = format!("{project_id}:");
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (k, v) = entry?;
            if k.value().starts_with(&prefix) {
                out.push(serde_json::from_slice::<ScheduleRecord>(v.value())?);
            }
        }
        Ok(out)
    }

    pub fn remove_schedule(&self, project_id: &str, function: &str) -> Result<bool> {
        let key = Self::schedule_key(project_id, function);
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(SCHEDULES)?;
            table.remove(key.as_str())?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    /// Read-modify-write just `last_run`. No-op if the schedule was removed
    /// concurrently (e.g. an undeploy raced the fire).
    pub fn update_schedule_last_run(
        &self,
        project_id: &str,
        function: &str,
        ts: u64,
    ) -> Result<()> {
        let key = Self::schedule_key(project_id, function);
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(SCHEDULES)?;
            // Copy out to an owned buffer so the read AccessGuard borrow ends
            // before we take the mutable borrow for insert.
            let existing = table.get(key.as_str())?.map(|d| d.value().to_vec());
            if let Some(bytes) = existing {
                let mut rec: ScheduleRecord = serde_json::from_slice(&bytes)?;
                rec.last_run = Some(ts);
                let out = serde_json::to_vec(&rec)?;
                table.insert(key.as_str(), out.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }
}
