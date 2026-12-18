//! The deployment each project serves (static-edge design, Part A "Which version"): one row per
//! project, written at an activation's commit point and read back at boot into the proxy's
//! in-memory table ([`ServedDeployments`](jkbase_common::served_deployment::ServedDeployments)).
//!
//! INVARIANT: a row, if present, names the version `live` points to. The control plane removes
//! the row before it swaps `live` (and so before `current_version` moves), and writes the new
//! one only at the commit point; the store backs that up by accepting a row only for the
//! project's stored `current_version` while it is Active or Hibernated, by dropping it in any
//! [`Store::update_project`] that leaves it behind, and by pruning at boot
//! ([`Store::prune_stale_served_deployments`]). Absent (take the VM path) for any project that
//! never committed, is between a swap and its commit point, needs redeploy, or was deleted
//! ([`Store::tombstone_project`] drops it in the transaction that frees the row).

use super::*;
pub use jkbase_common::served_deployment::ServedDeployment;

/// Why [`Store::put_served_deployment`] refused: the project's row no longer serves the entry's
/// version (its `current_version` moved, or it is not Active/Hibernated). Carried inside the
/// `anyhow::Error`; nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotServing {
    pub id: String,
    pub version: u64,
}

impl std::fmt::Display for NotServing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "project '{}' does not serve v{}; served deployment not recorded",
            self.id, self.version
        )
    }
}

impl std::error::Error for NotServing {}

/// Whether a stored row may stand beside `project`'s stored state.
pub(super) fn serves(project: &Project, entry: &ServedDeployment) -> bool {
    matches!(
        project.state,
        ProjectState::Active | ProjectState::Hibernated
    ) && project.current_version == Some(entry.version)
}

impl Store {
    /// Record that `project` now serves `version`: a fresh, never-reused deployment id and the
    /// activation time. The caller is at the commit point. Refused as
    /// [`put_served_deployment`](Self::put_served_deployment) refuses.
    pub fn record_served_deployment(
        &self,
        project: &Project,
        version: u64,
    ) -> Result<ServedDeployment> {
        let entry = ServedDeployment {
            deployment_id: projects::mint_generation(),
            version,
            activated_at: auth::timestamp(),
        };
        self.put_served_deployment(project, &entry)?;
        Ok(entry)
    }

    /// Write `entry` as `project`'s served deployment (a fresh one, or the one a refused
    /// activation withdrew, put back). Refused, in the same transaction as the write, when the
    /// row is gone or is another incarnation ([`ProjectWriteConflict`]: so an entry can never
    /// land for a project whose delete has committed), or when the stored row does not serve
    /// `entry.version` ([`NotServing`]: so an entry never names a version `current_version`, and
    /// with it `live`, has moved off).
    pub fn put_served_deployment(&self, project: &Project, entry: &ServedDeployment) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let projects = txn.open_table(PROJECTS)?;
            let stored = match projects.get(project.id.as_str())? {
                Some(data) => serde_json::from_slice::<Project>(data.value())?,
                None => {
                    let id = project.id.clone();
                    return Err(ProjectWriteConflict::Deleted { id }.into());
                }
            };
            if stored.generation != project.generation {
                let id = project.id.clone();
                return Err(ProjectWriteConflict::Superseded { id }.into());
            }
            if !serves(&stored, entry) {
                let (id, version) = (project.id.clone(), entry.version);
                return Err(NotServing { id, version }.into());
            }
            let mut table = txn.open_table(SERVED_DEPLOYMENTS)?;
            table.insert(project.id.as_str(), serde_json::to_vec(entry)?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_served_deployment(&self, project_id: &str) -> Result<Option<ServedDeployment>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SERVED_DEPLOYMENTS)?;
        match table.get(project_id)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    /// Every stored entry. An undecodable row is skipped (logged).
    pub fn list_served_deployments(&self) -> Result<Vec<(String, ServedDeployment)>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SERVED_DEPLOYMENTS)?;
        let mut out = Vec::new();
        for row in table.iter()? {
            let (key, value) = row?;
            match serde_json::from_slice(value.value()) {
                Ok(entry) => out.push((key.value().to_string(), entry)),
                Err(e) => tracing::warn!(project_id = key.value(), error = %e,
                    "undecodable served-deployment row skipped; the project takes the VM path"),
            }
        }
        Ok(out)
    }

    /// The boot read of the proxy's table: in one write transaction, DELETE every row whose
    /// project is gone, is not Active or Hibernated, or has moved `current_version` off the
    /// row's version (an older store, or any path that left one behind), and every undecodable
    /// row; return the rest. Deleted rather than skipped, so no later read can revive one.
    pub fn prune_stale_served_deployments(&self) -> Result<Vec<(String, ServedDeployment)>> {
        let txn = self.db.begin_write()?;
        let mut kept = Vec::new();
        {
            let projects = txn.open_table(PROJECTS)?;
            let mut table = txn.open_table(SERVED_DEPLOYMENTS)?;
            let mut stale = Vec::new();
            for row in table.iter()? {
                let (key, value) = row?;
                let id = key.value().to_string();
                let entry = serde_json::from_slice::<ServedDeployment>(value.value()).ok();
                let project = projects
                    .get(id.as_str())?
                    .and_then(|d| serde_json::from_slice::<Project>(d.value()).ok());
                match (entry, project) {
                    (Some(e), Some(p)) if serves(&p, &e) => kept.push((id, e)),
                    _ => stale.push(id),
                }
            }
            for id in &stale {
                tracing::warn!(project_id = %id,
                    "stale served-deployment row dropped at boot; the project takes the VM path");
                table.remove(id.as_str())?;
            }
        }
        txn.commit()?;
        Ok(kept)
    }

    /// Remove `project_id`'s row, returning it (`None` if there was none).
    pub fn remove_served_deployment(&self, project_id: &str) -> Result<Option<ServedDeployment>> {
        let txn = self.db.begin_write()?;
        let removed = {
            let mut table = txn.open_table(SERVED_DEPLOYMENTS)?;
            let old = table.remove(project_id)?;
            old.and_then(|v| serde_json::from_slice(v.value()).ok())
        };
        txn.commit()?;
        Ok(removed)
    }
}
