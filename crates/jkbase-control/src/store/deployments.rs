//! Deployment versions and the per-project deploy-version high-water mark.

use super::*;

/// Metadata for one immutable deployment of a project. The artifacts live on
/// disk at `{deploy_dir}/{project_id}/deployments/v{version}`; this records the
/// version history so the platform can list past deploys and roll back to one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeploymentMeta {
    pub project_id: String,
    pub version: u64,
    pub created_at: u64,
    /// Content-addressed layer digests this version deploys (base + app). Used to
    /// roll back to the exact layer set without rebuilding, and to refcount the
    /// shared base-store on prune so a blob a retained version still references is
    /// never GC'd. Empty for legacy (flat) deployments.
    #[serde(default)]
    pub layer_digests: Vec<String>,
}

impl Store {
    // -- Deployments --

    // Zero-padded so the compound key sorts by version within a project.
    fn deployment_key(project_id: &str, version: u64) -> String {
        format!("{project_id}:{version:020}")
    }

    pub fn save_deployment(&self, meta: &DeploymentMeta) -> Result<()> {
        let key = Self::deployment_key(&meta.project_id, meta.version);
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DEPLOYMENTS)?;
            let data = serde_json::to_vec(meta)?;
            table.insert(key.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_deployment(&self, project_id: &str, version: u64) -> Result<Option<DeploymentMeta>> {
        let key = Self::deployment_key(project_id, version);
        let txn = self.db.begin_read()?;
        let table = txn.open_table(DEPLOYMENTS)?;
        match table.get(key.as_str())? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    /// All deployments for a project, newest version first.
    pub fn list_deployments(&self, project_id: &str) -> Result<Vec<DeploymentMeta>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(DEPLOYMENTS)?;
        let prefix = format!("{project_id}:");
        let mut deployments = Vec::new();
        for entry in table.iter()? {
            let (key, value) = entry?;
            if key.value().starts_with(&prefix) {
                deployments.push(serde_json::from_slice::<DeploymentMeta>(value.value())?);
            }
        }
        deployments.sort_by_key(|d| std::cmp::Reverse(d.version));
        Ok(deployments)
    }

    pub fn remove_deployment(&self, project_id: &str, version: u64) -> Result<bool> {
        let key = Self::deployment_key(project_id, version);
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(DEPLOYMENTS)?;
            table.remove(key.as_str())?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    /// Allocate the project's next deployment version: one past both `floor` (the caller's view of
    /// the live/recorded versions) and every version ever allocated. Atomic (one write txn).
    pub fn allocate_deploy_version(&self, project_id: &str, floor: u64) -> Result<u64> {
        let txn = self.db.begin_write()?;
        let version = {
            let mut table = txn.open_table(DEPLOY_VERSION_HWM)?;
            let hwm = table.get(project_id)?.map(|v| v.value()).unwrap_or(0);
            let version = hwm.max(floor) + 1;
            table.insert(project_id, version)?;
            version
        };
        txn.commit()?;
        Ok(version)
    }

    /// Drop a project's version high-water mark (teardown).
    pub fn delete_deploy_version_hwm(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DEPLOY_VERSION_HWM)?;
            table.remove(project_id)?;
        }
        txn.commit()?;
        Ok(())
    }
}
