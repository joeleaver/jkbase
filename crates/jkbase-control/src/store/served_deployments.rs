//! The deployment each project serves (static-edge design, Part A "Which version"): one row per
//! project, written at an activation's commit point and read back at boot into the proxy's
//! in-memory table ([`ServedDeployments`](jkbase_common::served_deployment::ServedDeployments)).
//!
//! INVARIANT: an entry, if present, names the version `live` points to. The control plane
//! withdraws it before it swaps `live` (and so before `current_version` moves), and writes the new
//! one only at the commit point; the store backs that up by accepting an entry only for the
//! project's stored `current_version` while it is Active or Hibernated, by dropping it in any
//! write to the project that leaves it behind (`project_writes`), and by pruning at boot
//! ([`Store::prune_stale_served_deployments`]). None (take the VM path) for any project that
//! never committed, is between a swap and its commit point, needs redeploy, or was deleted
//! ([`Store::tombstone_project`] drops it in the transaction that frees the row).
//!
//! **A withdrawn entry leaves its id behind** ([`Row::Withdrawn`]), which every reader takes for no
//! entry. The project's access map is bound to that id (`access_map`): it must hold on while an
//! activation is under way, or after one died, yet not once an older server has activated
//! anything. An older server can't read the withdrawn form and deletes it when it starts, and it
//! deletes any entry when it deploys or rolls back, so either way the id is gone for good.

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

/// `caller`'s stored row, if it is still that incarnation and serves `entry`'s version.
fn serving_in(txn: &WriteTxn, caller: &Project, entry: &ServedDeployment) -> Result<Project> {
    let stored = project_writes::stored_in(txn, caller)?;
    if !serves(&stored, entry) {
        let (id, version) = (caller.id.clone(), entry.version);
        return Err(NotServing { id, version }.into());
    }
    Ok(stored)
}

/// Whether a stored row may stand beside `project`'s stored state.
pub(super) fn serves(project: &Project, entry: &ServedDeployment) -> bool {
    matches!(
        project.state,
        ProjectState::Active | ProjectState::Hibernated
    ) && project.current_version == Some(entry.version)
}

/// A stored row. The withdrawn form must not decode as a [`ServedDeployment`], or an older server
/// would serve it.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Row {
    Serving(ServedDeployment),
    /// Serves nothing; the id of the entry that was here.
    Withdrawn {
        withdrawn: String,
    },
}

impl Row {
    fn id(self) -> String {
        match self {
            Self::Serving(e) => e.deployment_id,
            Self::Withdrawn { withdrawn } => withdrawn,
        }
    }
}

/// `project_id`'s row; one that doesn't decode is none, and names no id.
fn row_in(txn: &impl ReadTxn, project_id: &str) -> Result<Option<Row>> {
    let table = txn.read_table(SERVED_DEPLOYMENTS)?;
    let row = table.get(project_id)?;
    Ok(row.and_then(|v| serde_json::from_slice(v.value()).ok()))
}

fn put_in(txn: &WriteTxn, project_id: &str, row: &Row) -> Result<()> {
    txn.open_table(SERVED_DEPLOYMENTS)?
        .insert(project_id, serde_json::to_vec(row)?.as_slice())?;
    Ok(())
}

/// The id of `project_id`'s last activation this store knows of, still served or withdrawn.
pub(super) fn id_in(txn: &impl ReadTxn, project_id: &str) -> Result<Option<String>> {
    Ok(row_in(txn, project_id)?.map(Row::id))
}

/// [`id_in`], or for a project without one a fresh id, stored as withdrawn.
pub(super) fn ensure_id_in(txn: &WriteTxn, project_id: &str) -> Result<String> {
    if let Some(id) = id_in(txn, project_id)? {
        return Ok(id);
    }
    let id = projects::mint_generation();
    let withdrawn = id.clone();
    put_in(txn, project_id, &Row::Withdrawn { withdrawn })?;
    Ok(id)
}

/// Withdraw `project_id`'s entry, returning it (`None` if it serves none).
pub(super) fn withdraw_in(txn: &WriteTxn, project_id: &str) -> Result<Option<ServedDeployment>> {
    match row_in(txn, project_id)? {
        Some(Row::Serving(entry)) => {
            let withdrawn = entry.deployment_id.clone();
            put_in(txn, project_id, &Row::Withdrawn { withdrawn })?;
            Ok(Some(entry))
        }
        Some(Row::Withdrawn { .. }) => Ok(None),
        None => {
            // Perhaps one that doesn't decode.
            txn.open_table(SERVED_DEPLOYMENTS)?.remove(project_id)?;
            Ok(None)
        }
    }
}

/// What a project's row allows its entry to be.
pub(super) enum Fit {
    Keep,
    /// Its version, but not running from it (needs redeploy).
    Withdraw,
    /// Another version's: whoever moved the version skipped the withdrawal.
    Remove,
}

pub(super) fn fit_in(txn: &WriteTxn, project: &Project) -> Result<Fit> {
    Ok(match row_in(txn, &project.id)? {
        Some(Row::Serving(e)) if project.current_version != Some(e.version) => Fit::Remove,
        Some(Row::Serving(e)) if !serves(project, &e) => Fit::Withdraw,
        _ => Fit::Keep,
    })
}

impl Store {
    /// The commit point: `project` now serves `version`, under a fresh, never-reused deployment id,
    /// and the access map staged for that version is in force with it (`access_map`), both or
    /// neither. Refused as [`put_served_deployment`](Self::put_served_deployment) refuses.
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
        #[cfg(any(test, feature = "test-support"))]
        if self
            .activation_commit_fault
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("injected activation commit failure");
        }
        let txn = self.db.begin_write()?;
        let stored = serving_in(&txn, project, &entry)?;
        access_map::commit_in(&txn, &stored, &entry)?;
        put_in(&txn, &project.id, &Row::Serving(entry.clone()))?;
        txn.commit()?;
        Ok(entry)
    }

    /// Put back the entry a refused activation withdrew. Refused, in the same transaction as the write, when the
    /// row is gone or is another incarnation ([`ProjectWriteConflict`]: so an entry can never
    /// land for a project whose delete has committed), or when the stored row does not serve
    /// `entry.version` ([`NotServing`]: so an entry never names a version `current_version`, and
    /// with it `live`, has moved off).
    pub fn put_served_deployment(&self, project: &Project, entry: &ServedDeployment) -> Result<()> {
        let txn = self.db.begin_write()?;
        serving_in(&txn, project, entry)?;
        put_in(&txn, &project.id, &Row::Serving(entry.clone()))?;
        txn.commit()
    }

    /// Test-only: while `on`, [`Self::record_served_deployment`] fails.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_activation_commits(&self, on: bool) {
        self.activation_commit_fault
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn get_served_deployment(&self, project_id: &str) -> Result<Option<ServedDeployment>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SERVED_DEPLOYMENTS)?;
        match table.get(project_id)? {
            Some(data) => match serde_json::from_slice(data.value())? {
                Row::Serving(entry) => Ok(Some(entry)),
                Row::Withdrawn { .. } => Ok(None),
            },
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
                Ok(Row::Serving(entry)) => out.push((key.value().to_string(), entry)),
                Ok(Row::Withdrawn { .. }) => {}
                Err(e) => tracing::warn!(project_id = key.value(), error = %e,
                    "undecodable served-deployment row skipped; the project takes the VM path"),
            }
        }
        Ok(out)
    }

    /// The boot read of the proxy's table: in one write transaction, DELETE every row whose
    /// project is gone, is not Active or Hibernated, or has moved `current_version` off the
    /// row's version (an older store, or any path that left one behind), and every undecodable
    /// row; return the rest. Deleted rather than skipped, so no later read can revive one. A
    /// withdrawn row of a live project stays, unreturned: its access map hangs on it.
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
                let entry = serde_json::from_slice::<Row>(value.value()).ok();
                let project = projects
                    .get(id.as_str())?
                    .and_then(|d| serde_json::from_slice::<Project>(d.value()).ok());
                match (entry, project) {
                    (Some(Row::Serving(e)), Some(p)) if serves(&p, &e) => kept.push((id, e)),
                    (Some(Row::Withdrawn { .. }), Some(_)) => {}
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

    /// Withdraw `project_id`'s entry, returning it (`None` if it serves none).
    pub fn withdraw_served_deployment(&self, project_id: &str) -> Result<Option<ServedDeployment>> {
        let txn = self.db.begin_write()?;
        let entry = withdraw_in(&txn, project_id)?;
        txn.commit()?;
        Ok(entry)
    }

    /// Remove `project_id`'s row, its id included (teardown), returning the entry it served.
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
