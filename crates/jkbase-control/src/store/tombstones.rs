//! Project-delete tombstones: the durable "deleting" state that keeps a deleted project's id
//! unregistrable until every piece of its per-id state is gone.
//!
//! Project ids are a GLOBAL first-come slug namespace and nearly every per-project resource is
//! keyed by the bare id (data disk `{id}.img`, secrets, object-store root, git repo, issuer
//! keys, …). If delete removed the row and then a cleanup step failed, the next tenant to
//! register the slug would inherit whatever survived. So delete swaps the `PROJECTS` row for a
//! tombstone in ONE transaction, [`Store::create_project`] refuses a tombstoned id in the
//! same transaction that inserts, and the tombstone is cleared only after cleanup succeeds.

use super::cdn_mark::CdnWrite;
use super::*;

/// A deleted project whose cleanup has not (yet) fully succeeded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectTombstone {
    pub project_id: String,
    /// The tenant that owned the project when it was deleted. Nothing is ever AUTHORIZED
    /// against it, but billing relies on it: every cleanup pass charges the slow tier's early
    /// deletes to this owner (`ObjectStoreHooks::release_root`), and the boot sweep leaves a
    /// tombstoned id's object-store root to those passes for that reason.
    pub tenant_id: Option<String>,
    pub deleted_at: u64,
    /// Cleanup attempts that have failed so far.
    pub failed_attempts: u32,
    /// What the last failed attempt reported.
    pub last_error: Option<String>,
    /// The incarnation deleted ([`Project::generation`]). Until the tombstone is cleared, its
    /// off-host files still being let go of (a send cut by the delete, the root's release)
    /// count into the owner's backup ledger under this generation, and only this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// The named totals the delete moved into the owner's tail: a named total of the same
    /// incarnation set later (a version named as the delete began) adds only what exceeds it.
    #[serde(default)]
    pub backup_retired: Usage,
    /// The CDN zone it had, which holds the name until it is out of use. Its own record says that
    /// too, unless it is damaged ([`cdn_damaged`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdn_zone: Option<u64>,
}

impl Store {
    /// Atomically remove `id`'s project row (and its served deployment) and leave a tombstone in
    /// its place. `None` (and
    /// nothing written) if the project doesn't exist. A tombstone already present (an earlier
    /// delete's cleanup still pending) is kept as is. Asks nothing about mail: a customer's request
    /// goes by [`Store::tombstone_project_with`].
    pub fn tombstone_project(&self, id: &str) -> Result<Option<Project>> {
        Self::tombstone_in(self.cdn_write()?, id)
    }

    /// Does what [`Self::tombstone_project`] says, and commits. For a caller with something to ask
    /// first, in the same transaction; it takes that whole, so that none can leave out the CDN zone
    /// or that this counts as a write to the CDN's records.
    pub(super) fn tombstone_in(txn: CdnWrite<'_>, id: &str) -> Result<Option<Project>> {
        let project = {
            let mut projects = txn.open_table(PROJECTS)?;
            let removed = projects.remove(id)?;
            match removed {
                Some(data) => serde_json::from_slice::<Project>(data.value())?,
                None => return Ok(None), // nothing written
            }
        };
        // In the transaction that removes the row, so no backup item outlives it un-retired
        // and none can be made for it after (P0-CAT-1).
        backup_catalogue::retire_in(&txn, id, Which::All(project.generation.as_deref()))?;
        let retired = backup_ledger::retire_named_in(&txn, &project)?;
        {
            let mut tombs = txn.open_table(PROJECT_TOMBSTONES)?;
            if tombs.get(id)?.is_none() {
                let tomb = ProjectTombstone {
                    project_id: id.to_string(),
                    tenant_id: project.tenant_id.clone(),
                    deleted_at: auth::timestamp(),
                    failed_attempts: 0,
                    last_error: None,
                    generation: project.generation.clone(),
                    backup_retired: retired,
                    cdn_zone: None,
                };
                tombs.insert(id, serde_json::to_vec(&tomb)?.as_slice())?;
            }
        }
        // From here the project's CDN zone is on its way out, and nobody else ever gets it.
        let had_cdn = cdn_zones::retire_in(&txn, id, auth::timestamp())?;
        project_owners::remove_in(&txn, &project)?;
        db_incarnation::forget_in(&txn, id)?;
        db_restores::forget_in(&txn, id)?;
        earlier_vms::forget_in(&txn, id)?;
        // The served deployment goes with the row: the deleted incarnation serves nothing from
        // here on, and nothing of it is left for whoever registers the id next.
        txn.open_table(SERVED_DEPLOYMENTS)?.remove(id)?;
        match had_cdn {
            true => txn.commit()?,
            false => txn.commit_uncounted()?,
        }
        Ok(Some(project))
    }

    pub fn get_project_tombstone(&self, id: &str) -> Result<Option<ProjectTombstone>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECT_TOMBSTONES)?;
        match table.get(id)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    pub fn list_project_tombstones(&self) -> Result<Vec<ProjectTombstone>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECT_TOMBSTONES)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (_key, value) = entry?;
            out.push(serde_json::from_slice(value.value())?);
        }
        Ok(out)
    }

    /// Record a failed cleanup attempt (the tombstone stays). No-op if it was cleared meanwhile.
    pub fn record_tombstone_failure(&self, id: &str, error: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(PROJECT_TOMBSTONES)?;
            let current: Option<ProjectTombstone> = match table.get(id)? {
                Some(data) => Some(serde_json::from_slice(data.value())?),
                None => None,
            };
            if let Some(mut tomb) = current {
                tomb.failed_attempts = tomb.failed_attempts.saturating_add(1);
                tomb.last_error = Some(error.to_string());
                table.insert(id, serde_json::to_vec(&tomb)?.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Clear `id`'s tombstone, freeing the id for registration. Call ONLY once every cleanup
    /// step has succeeded.
    pub fn clear_project_tombstone(&self, id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(PROJECT_TOMBSTONES)?;
            table.remove(id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }
}
