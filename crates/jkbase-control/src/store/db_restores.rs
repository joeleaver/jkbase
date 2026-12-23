//! Each project's **last managed-DB restore**: which backup, and how it ended, so its owner can be
//! told ([`Store::begin_db_restore`] → [`Store::end_db_restore`]).
//!
//! - **The row is the claim.** One restore runs per project: two would share the guest's staging
//!   directory. Beginning one while another runs is refused in the transaction that would write it.
//! - **A restore ends only its own row** (by `restore_id`): one that outlives its project, or a
//!   server that gave it up, changes nothing of whoever came after.
//! - The row goes in the transaction that deletes the project, so a re-registered id shows its new
//!   owner nothing. A dropped database keeps it: the restore it may have cut off must still end.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RestoreStatus {
    Running,
    Done,
    Failed,
}

/// A project's last restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbRestore {
    /// Random, never reused.
    pub restore_id: String,
    pub backup_id: String,
    pub status: RestoreStatus,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    /// Why it failed, in words fit for the owner.
    pub reason: Option<String>,
    /// The restore before it brought this same backup into this same database, and went well. The
    /// engine skips the backup it restored last. `false` when that isn't known.
    pub same_as_last: bool,
    /// The database restored into ([`DbIncarnation::incarnation`]), if one was on record.
    db_incarnation: Option<String>,
}

/// What [`Store::begin_db_restore`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreStart {
    Started(DbRestore),
    /// Another is still running.
    Busy,
    /// The project is gone, or no longer that tenant's.
    NoProject,
}

fn read(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    id: &str,
) -> Result<Option<DbRestore>> {
    Ok(match table.get(id)? {
        Some(v) => Some(serde_json::from_slice(v.value())?),
        None => None,
    })
}

/// Forget `project_id`'s last restore inside `txn` (its project is being deleted).
pub(super) fn forget_in(txn: &redb::WriteTransaction, project_id: &str) -> Result<()> {
    txn.open_table(DB_RESTORES)?.remove(project_id)?;
    Ok(())
}

impl Store {
    /// Record that `project_id`'s database is being restored from `backup_id`.
    pub fn begin_db_restore(
        &self,
        project_id: &str,
        tenant_id: &str,
        backup_id: &str,
    ) -> Result<RestoreStart> {
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(RestoreStart::NoProject);
        }
        let db_incarnation = db_incarnation::current_in(&txn, project_id)?.map(|i| i.incarnation);
        let row = {
            let mut table = txn.open_table(DB_RESTORES)?;
            let last = read(&table, project_id)?;
            if last
                .as_ref()
                .is_some_and(|l| l.status == RestoreStatus::Running)
            {
                return Ok(RestoreStart::Busy);
            }
            let row = DbRestore {
                restore_id: format!("rst_{}", projects::mint_generation()),
                backup_id: backup_id.to_string(),
                status: RestoreStatus::Running,
                started_at_ms: auth::timestamp_ms(),
                ended_at_ms: None,
                reason: None,
                same_as_last: last.is_some_and(|l| {
                    l.status == RestoreStatus::Done
                        && l.backup_id == backup_id
                        && l.db_incarnation.is_some()
                        && l.db_incarnation == db_incarnation
                }),
                db_incarnation,
            };
            table.insert(project_id, serde_json::to_vec(&row)?.as_slice())?;
            row
        };
        txn.commit()?;
        Ok(RestoreStart::Started(row))
    }

    /// Record how the restore `restore_id` ended: `Err` says why it failed. False, and nothing
    /// written, if it isn't the project's running one.
    pub fn end_db_restore(
        &self,
        project_id: &str,
        restore_id: &str,
        outcome: Result<(), &str>,
    ) -> Result<bool> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DB_RESTORES)?;
            let Some(mut row) = read(&table, project_id)?
                .filter(|r| r.restore_id == restore_id && r.status == RestoreStatus::Running)
            else {
                return Ok(false);
            };
            row.end(outcome);
            table.insert(project_id, serde_json::to_vec(&row)?.as_slice())?;
        }
        txn.commit()?;
        Ok(true)
    }

    pub fn last_db_restore(&self, project_id: &str) -> Result<Option<DbRestore>> {
        read(&self.db.begin_read()?.open_table(DB_RESTORES)?, project_id)
    }

    /// Fail every restore on record as running, for `reason`: at boot nothing drives one any more.
    /// Returns them, as they ended, each with its project.
    pub fn fail_running_db_restores(&self, reason: &str) -> Result<Vec<(String, DbRestore)>> {
        let txn = self.db.begin_write()?;
        let mut cut_off = Vec::new();
        {
            let mut table = txn.open_table(DB_RESTORES)?;
            for entry in table.iter()? {
                let (id, row) = entry?;
                let row: DbRestore = serde_json::from_slice(row.value())?;
                if row.status == RestoreStatus::Running {
                    cut_off.push((id.value().to_string(), row));
                }
            }
            for (id, row) in &mut cut_off {
                row.end(Err(reason));
                table.insert(id.as_str(), serde_json::to_vec(row)?.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(cut_off)
    }
}

impl DbRestore {
    fn end(&mut self, outcome: Result<(), &str>) {
        self.status = match outcome {
            Ok(()) => RestoreStatus::Done,
            Err(_) => RestoreStatus::Failed,
        };
        self.ended_at_ms = Some(auth::timestamp_ms());
        self.reason = outcome.err().map(str::to_string);
    }
}
