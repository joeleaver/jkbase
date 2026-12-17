//! The deployment each project serves (static-edge design, Part A "Which version"): one row per
//! project, written at an activation's commit point and read back at boot into the proxy's
//! in-memory table ([`ServedDeployments`](jkbase_common::served_deployment::ServedDeployments)).
//!
//! Absent for any project that must take the VM path: never committed, needs-redeploy
//! ([`Store::update_project`] drops it in the same transaction that writes that state) and
//! deleted ([`Store::tombstone_project`] drops it in the transaction that frees the row).

use super::*;
pub use jkbase_common::served_deployment::ServedDeployment;

impl Store {
    /// Record that `project` (the incarnation its `generation` names) now serves `version`: a
    /// fresh, never-reused deployment id and the activation time. The caller is at the commit
    /// point. Refused ([`ProjectWriteConflict`]) when the row is gone or is another incarnation
    /// (deleted and re-registered meanwhile), checked in the same transaction as the write, so
    /// an entry can never land for a project whose delete has committed.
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
        let txn = self.db.begin_write()?;
        {
            let projects = txn.open_table(PROJECTS)?;
            let stored = match projects.get(project.id.as_str())? {
                Some(data) => serde_json::from_slice::<Project>(data.value())?.generation,
                None => {
                    let id = project.id.clone();
                    return Err(ProjectWriteConflict::Deleted { id }.into());
                }
            };
            if stored != project.generation {
                let id = project.id.clone();
                return Err(ProjectWriteConflict::Superseded { id }.into());
            }
            let mut table = txn.open_table(SERVED_DEPLOYMENTS)?;
            table.insert(project.id.as_str(), serde_json::to_vec(&entry)?.as_slice())?;
        }
        txn.commit()?;
        Ok(entry)
    }

    pub fn get_served_deployment(&self, project_id: &str) -> Result<Option<ServedDeployment>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SERVED_DEPLOYMENTS)?;
        match table.get(project_id)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    /// Every stored entry, for the boot rebuild of the proxy's table. An undecodable row is
    /// skipped (logged): its project takes the VM path until its next activation.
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

    pub fn remove_served_deployment(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(SERVED_DEPLOYMENTS)?;
            table.remove(project_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }
}
