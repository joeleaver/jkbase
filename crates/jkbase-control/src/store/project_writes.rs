//! Changing an existing project row.
//!
//! **Invariant: a writer changes the fields it means to, in the transaction that reads the row.**
//! Wake, hibernate, the domain cache and a deploy all write one row, and none holds the others'
//! lock. A write of a whole copy puts back whatever another changed since the copy was read; an old
//! `current_version` among it reopens files a deploy closed (`access_map`), or loses the deploy. So
//! there is no whole-row write, and only [`Store::activate_version`] and [`Store::undo_activation`]
//! move `current_version`.
//!
//! The caller's copy only says WHICH incarnation it means: a row deleted or re-registered since
//! refuses the write ([`ProjectWriteConflict`]). The caller drops it, never recreates the project.

use super::served_deployments::Fit;
use super::*;

/// The stored row of `caller`'s project, if it is still the incarnation that copy was read from.
pub(super) fn stored_in(txn: &WriteTxn, caller: &Project) -> Result<Project> {
    let id = &caller.id;
    let stored: Project = match txn.open_table(PROJECTS)?.get(id.as_str())? {
        Some(v) => serde_json::from_slice(v.value())?,
        None => return Err(ProjectWriteConflict::Deleted { id: id.clone() }.into()),
    };
    // Both `None` only for a legacy row written behind `open`'s backfill (never in production):
    // the copy then matches the only incarnation there has been.
    if stored.generation != caller.generation {
        return Err(ProjectWriteConflict::Superseded { id: id.clone() }.into());
    }
    Ok(stored)
}

impl Store {
    /// Apply `change` to the stored row and return it. A served deployment the row no longer serves
    /// goes in the same transaction; the caller resyncs the in-memory table.
    pub(super) fn change_project(
        &self,
        caller: &Project,
        change: impl FnOnce(&mut Project),
    ) -> Result<Project> {
        let txn = self.db.begin_write()?;
        let mut row = stored_in(&txn, caller)?;
        change(&mut row);
        txn.open_table(PROJECTS)?
            .insert(row.id.as_str(), serde_json::to_vec(&row)?.as_slice())?;
        match served_deployments::fit_in(&txn, &row)? {
            Fit::Keep => {}
            Fit::Withdraw => drop(served_deployments::withdraw_in(&txn, &row.id)?),
            Fit::Remove => drop(
                txn.open_table(SERVED_DEPLOYMENTS)?
                    .remove(row.id.as_str())?,
            ),
        }
        txn.commit()?;
        Ok(row)
    }

    pub fn set_project_state(&self, caller: &Project, state: ProjectState) -> Result<Project> {
        self.change_project(caller, |p| p.state = state)
    }

    pub fn set_project_domains(&self, caller: &Project, domains: Vec<String>) -> Result<Project> {
        self.change_project(caller, |p| p.domains = domains)
    }

    /// `live` points to `version`'s tree now. Its access map must have been staged before.
    pub fn activate_version(&self, caller: &Project, version: u64) -> Result<Project> {
        #[cfg(any(test, feature = "test-support"))]
        if self
            .version_write_fault
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("injected version write failure");
        }
        self.change_project(caller, |p| {
            p.current_version = Some(version);
            p.state = ProjectState::Active;
        })
    }

    /// A refused activation is undone and `live` is back on `version`. The state goes back to
    /// `state` only if it is still the activation's own Active.
    pub fn undo_activation(
        &self,
        caller: &Project,
        version: Option<u64>,
        state: ProjectState,
    ) -> Result<Project> {
        self.change_project(caller, |p| {
            p.current_version = version;
            if p.state == ProjectState::Active {
                p.state = state;
            }
        })
    }

    /// Test-only: while `on`, [`Self::activate_version`] fails.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_version_writes(&self, on: bool) {
        self.version_write_fault
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test-only: the whole-row write of a server from before this module, as it did it. Sets up
    /// rows, and plays that server.
    #[cfg(any(test, feature = "test-support"))]
    pub fn update_project(&self, project: &Project) -> Result<()> {
        let txn = self.db.begin_write()?;
        let stored = stored_in(&txn, project)?;
        anyhow::ensure!(
            stored.tenant_id == project.tenant_id,
            "project '{}': update_project cannot change its tenant",
            project.id
        );
        txn.open_table(PROJECTS)?
            .insert(project.id.as_str(), serde_json::to_vec(project)?.as_slice())?;
        {
            let mut served = txn.open_table(SERVED_DEPLOYMENTS)?;
            let stale = match served.get(project.id.as_str())? {
                Some(v) => serde_json::from_slice::<ServedDeployment>(v.value())
                    .map_or(true, |e| !served_deployments::serves(project, &e)),
                None => false,
            };
            if stale {
                served.remove(project.id.as_str())?;
            }
        }
        txn.commit()
    }
}
