//! Connected-repo build triggers (build · D).

use super::*;

/// Per-project connected-repo build-trigger credentials (build · D). Stored
/// once per project in the `REPO_TRIGGERS` table. Absent until the tenant mints
/// a git-push token via `jkbase repo connect`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoTriggerConfig {
    pub project_id: String,
    /// The tenant that minted the token. Authentication re-checks this against
    /// the project's *current* owner, so a record that outlives a delete/recreate
    /// of the same project slug can't authenticate a different tenant's push.
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// SHA-256 (hex) of the per-project git-push token, or `None` if not minted.
    /// The plaintext token is shown once at mint time and never stored.
    pub git_token_fingerprint: Option<String>,
    pub git_token_created_at: u64,
}

impl Store {
    // -- Connected-repo build triggers (build · D) --

    /// Load a project's repo-trigger credentials, or `None` if it has none yet.
    pub fn get_repo_trigger(&self, project_id: &str) -> Result<Option<RepoTriggerConfig>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(REPO_TRIGGERS)?;
        match table.get(project_id)? {
            Some(value) => Ok(Some(serde_json::from_slice(value.value())?)),
            None => Ok(None),
        }
    }

    pub fn save_repo_trigger(&self, cfg: &RepoTriggerConfig) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(REPO_TRIGGERS)?;
            let data = serde_json::to_vec(cfg)?;
            table.insert(cfg.project_id.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Remove a project's repo-trigger credentials (project teardown). Returns
    /// whether a record existed.
    pub fn delete_repo_trigger(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(REPO_TRIGGERS)?;
            table.remove(project_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }
}
