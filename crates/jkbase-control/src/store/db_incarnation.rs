//! Managed-DB incarnations: which database a database backup item belongs to. Design:
//! docs/cold-storage-tier-design.md, "The life of a copy" (retired when the database is deleted).
//!
//! - **One item per database, not per project** (P0-CAT-2). A project can drop its database and
//!   later get a new one; both live under the same project generation. Each is its own
//!   incarnation, minted when a deploy first commits it ([`Store::set_deployed_tier`]), and a
//!   copy carries the one read before its data was taken. [`Store::db_backup_item`] refuses a
//!   copy whose incarnation is gone or replaced, so a dropped database's data never lands in a
//!   fresh item, and a new database never joins the old one's.
//! - **The drop and the retire are one transaction** ([`Store::record_db_dropped`]): there is no
//!   window, crash included, where the database is recorded gone but its item is still live.
//! - Rows carry the project generation, so one left by a delete whose cleanup failed matches no
//!   later incarnation of the slug; the delete transactions remove it anyway.

use super::*;

/// One managed database's identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbIncarnation {
    /// The project incarnation it was made under ([`Project::generation`]).
    pub project_generation: String,
    /// Random 128-bit id (hex), never reused.
    pub incarnation: String,
}

/// The generation of the project that `project_id` names now, if any.
pub(super) fn current_generation(txn: &impl ReadTxn, project_id: &str) -> Result<Option<String>> {
    Ok(match txn.read_table(PROJECTS)?.get(project_id)? {
        Some(v) => serde_json::from_slice::<Project>(v.value())?.generation,
        None => None,
    })
}

/// `project_id`'s incarnation, if it has one under its current generation.
pub(super) fn current_in(txn: &impl ReadTxn, project_id: &str) -> Result<Option<DbIncarnation>> {
    let Some(generation) = current_generation(txn, project_id)? else {
        return Ok(None);
    };
    let row = match txn.read_table(DB_INCARNATIONS)?.get(project_id)? {
        Some(v) => serde_json::from_slice::<DbIncarnation>(v.value())?,
        None => return Ok(None),
    };
    Ok((row.project_generation == generation).then_some(row))
}

/// Mint `project_id`'s incarnation inside `txn` unless it has one. `None` if the project
/// doesn't exist (or has no generation yet).
pub(super) fn ensure_in(
    txn: &redb::WriteTransaction,
    project_id: &str,
) -> Result<Option<DbIncarnation>> {
    if let Some(row) = current_in(txn, project_id)? {
        return Ok(Some(row));
    }
    let Some(project_generation) = current_generation(txn, project_id)? else {
        return Ok(None);
    };
    let row = DbIncarnation {
        project_generation,
        incarnation: projects::mint_generation(),
    };
    txn.open_table(DB_INCARNATIONS)?
        .insert(project_id, serde_json::to_vec(&row)?.as_slice())?;
    Ok(Some(row))
}

/// Forget `project_id`'s incarnation inside `txn` (its project is being deleted).
pub(super) fn forget_in(txn: &redb::WriteTransaction, project_id: &str) -> Result<()> {
    txn.open_table(DB_INCARNATIONS)?.remove(project_id)?;
    Ok(())
}

/// Mint an incarnation for every project that has a managed DB on record (a deployed tier)
/// but none yet: databases deployed before incarnations existed. Run by [`Store::open`].
pub(super) fn backfill(txn: &redb::WriteTransaction) -> Result<usize> {
    let mut ids = Vec::new();
    for entry in txn.open_table(DB_DEPLOYED_TIER)?.iter()? {
        ids.push(entry?.0.value().to_string());
    }
    let mut minted = 0;
    for id in ids {
        let had = current_in(txn, &id).map(|i| i.is_some());
        match had.and_then(|had| Ok(!had && ensure_in(txn, &id)?.is_some())) {
            Ok(new) => minted += usize::from(new),
            // No reason not to open the store.
            Err(e) => tracing::error!(project = %id, error = %format!("{e:#}"),
                "can't tell whether the project's database has an incarnation"),
        }
    }
    Ok(minted)
}

impl Store {
    /// `project_id`'s current managed-DB incarnation, if it has a database on record. Read it
    /// before taking a backup's data and carry it with the copy.
    pub fn db_incarnation(&self, project_id: &str) -> Result<Option<DbIncarnation>> {
        let txn = self.db.begin_read()?;
        current_in(&txn, project_id)
    }

    /// The database of `project_id` is being destroyed: in ONE transaction, forget its
    /// incarnation and retire its live backup items, queueing their retire notes. Call it once
    /// the drop is certain to go ahead and before anything is destroyed. Returns how many
    /// items were retired.
    pub fn record_db_dropped(&self, project_id: &str) -> Result<usize> {
        let txn = self.db.begin_write()?;
        forget_in(&txn, project_id)?;
        let databases = Which::Kind(jkbase_backup::ItemKind::Database);
        let n = backup_catalogue::retire_in(&txn, project_id, databases)?;
        txn.commit()?;
        Ok(n)
    }
}
