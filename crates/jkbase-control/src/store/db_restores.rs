//! Each project's **last managed-DB restore**: which backup, and how it ended, so its owner can be
//! told ([`Store::begin_db_restore`] → [`Store::end_db_restore`]).
//!
//! - **The row is the claim.** One restore runs per project: two would share the guest's staging
//!   directory. Beginning one while another runs is refused in the transaction that would write it.
//! - **A restore ends only its own row** (by `restore_id`): one that outlives its project, or a
//!   server that gave it up, changes nothing of whoever came after.
//! - **A row is its project's, not its id's.** It goes in the transaction that deletes the project,
//!   and carries the project's generation, as a server from before this table deletes without it: a
//!   re-registered id shows its new owner nothing. A dropped database keeps it: the restore it may
//!   have cut off must still end.
//! - **A row that can't be read is no row** (it is logged): it must hold up neither its project's
//!   next restore nor, at boot, the other projects'.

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
    /// It ended without an error, but may have changed nothing ([`Restored::MaybeSkipped`]).
    pub maybe_skipped: bool,
    /// The project incarnation it is of ([`Project::generation`]).
    project_generation: Option<String>,
}

/// How a restore that didn't fail ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restored {
    /// The database holds the backup.
    Yes,
    /// The guest's agent is one that lets the engine skip the backup it restored last, and doesn't
    /// say whether it did.
    MaybeSkipped,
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

fn parse(id: &str, row: &[u8]) -> Option<DbRestore> {
    serde_json::from_slice(row)
        .inspect_err(
            |e| tracing::warn!(project = %id, error = %e, "db restore row can't be read; ignored"),
        )
        .ok()
}

/// The last restore of `id`'s current incarnation.
fn read_in(txn: &impl ReadTxn, id: &str) -> Result<Option<DbRestore>> {
    let table = txn.read_table(DB_RESTORES)?;
    let Some(row) = table.get(id)? else {
        return Ok(None);
    };
    let generation = db_incarnation::current_generation(txn, id)?;
    Ok(parse(id, row.value()).filter(|r| r.project_generation == generation))
}

fn write_in(txn: &redb::WriteTransaction, id: &str, row: &DbRestore) -> Result<()> {
    txn.open_table(DB_RESTORES)?
        .insert(id, serde_json::to_vec(row)?.as_slice())?;
    Ok(())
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
        if read_in(&txn, project_id)?.is_some_and(|l| l.status == RestoreStatus::Running) {
            return Ok(RestoreStart::Busy);
        }
        let row = DbRestore {
            restore_id: format!("rst_{}", projects::mint_generation()),
            backup_id: backup_id.to_string(),
            status: RestoreStatus::Running,
            started_at_ms: auth::timestamp_ms(),
            ended_at_ms: None,
            reason: None,
            maybe_skipped: false,
            project_generation: db_incarnation::current_generation(&txn, project_id)?,
        };
        write_in(&txn, project_id, &row)?;
        txn.commit()?;
        Ok(RestoreStart::Started(row))
    }

    /// Record how the restore `restore_id` ended: `Err` says why it failed. False, and nothing
    /// written, if it isn't the project's running one.
    pub fn end_db_restore(
        &self,
        project_id: &str,
        restore_id: &str,
        outcome: Result<Restored, &str>,
    ) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let Some(mut row) = read_in(&txn, project_id)?
            .filter(|r| r.restore_id == restore_id && r.status == RestoreStatus::Running)
        else {
            return Ok(false);
        };
        row.end(outcome);
        write_in(&txn, project_id, &row)?;
        txn.commit()?;
        Ok(true)
    }

    pub fn last_db_restore(&self, project_id: &str) -> Result<Option<DbRestore>> {
        read_in(&self.db.begin_read()?, project_id)
    }

    /// Fail every restore on record as running, for `reason`: at boot nothing drives one any more.
    /// Returns them, as they ended, each with its project.
    pub fn fail_running_db_restores(&self, reason: &str) -> Result<Vec<(String, DbRestore)>> {
        let txn = self.db.begin_write()?;
        let mut cut_off = Vec::new();
        for entry in txn.open_table(DB_RESTORES)?.iter()? {
            let (id, row) = entry?;
            if let Some(row) = parse(id.value(), row.value())
                && row.status == RestoreStatus::Running
            {
                cut_off.push((id.value().to_string(), row));
            }
        }
        for (id, row) in &mut cut_off {
            row.end(Err(reason));
            write_in(&txn, id, row)?;
        }
        txn.commit()?;
        Ok(cut_off)
    }
}

impl DbRestore {
    fn end(&mut self, outcome: Result<Restored, &str>) {
        self.status = match outcome {
            Ok(_) => RestoreStatus::Done,
            Err(_) => RestoreStatus::Failed,
        };
        self.ended_at_ms = Some(auth::timestamp_ms());
        self.maybe_skipped = outcome == Ok(Restored::MaybeSkipped);
        self.reason = outcome.err().map(str::to_string);
    }
}
