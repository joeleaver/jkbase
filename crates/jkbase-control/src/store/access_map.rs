//! Each project's access map in force: who may read its stored files
//! (docs/static-edge-cdn-design.md Part B, "When the map changes").
//!
//! **Invariant: no failure widens it.** Every activation settles the map BEFORE `live` and
//! `current_version` move, so the row says what holds on either side of that move:
//!
//! - [`Store::stage_access`] puts the new version's map beside the one in force. While the project
//!   is on that version, and until [`Store::commit_access`] at the commit point, a key has a class
//!   only where BOTH give it. So a narrowing holds as soon as the version moves and a widening only
//!   from the commit point; a crash in between, or a commit that can't be written, leaves the
//!   narrower of the two.
//! - A rollback stages only what the map in force already allows ([`Store::stage_rollback_access`]).
//! - An activation that brings no map of its own (a schema push) still moves the version, so it
//!   first makes the map in force the current one ([`Store::settle_access`]). Otherwise it would
//!   leave behind, and so undo, a narrowing whose commit never got written.
//!
//! The row is bound to the project's generation, so a recreated slug starts private. No row: every
//! key is private.

use super::*;
use jkbase_common::config::AccessMap;

/// Unknown fields refuse the row: what a newer server added may be a restriction.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccessRow {
    generation: String,
    current: AccessMap,
    /// Staged by an activation, in force only together with `current`.
    next: Option<Staged>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Staged {
    version: u64,
    map: AccessMap,
}

impl AccessRow {
    fn decode(bytes: &[u8], project_id: &str) -> Result<Self> {
        serde_json::from_slice(bytes).with_context(|| format!("stored access map of {project_id}"))
    }

    /// What holds for `project`, read in the transaction this row was.
    fn in_force(self, project: &Project) -> AccessMap {
        if project.generation.as_ref() != Some(&self.generation) {
            return AccessMap::default();
        }
        match self.next {
            Some(n) if project.current_version == Some(n.version) => self.current.narrow(&n.map),
            _ => self.current,
        }
    }
}

/// The stored project, if it is still the incarnation `caller` holds.
fn same_project(txn: &WriteTxn, caller: &Project) -> Result<(Project, String)> {
    let projects = txn.open_table(PROJECTS)?;
    let id = caller.id.clone();
    let stored: Project = match projects.get(id.as_str())? {
        Some(v) => serde_json::from_slice(v.value())?,
        None => return Err(ProjectWriteConflict::Deleted { id }.into()),
    };
    if stored.generation != caller.generation {
        return Err(ProjectWriteConflict::Superseded { id }.into());
    }
    let generation = stored
        .generation
        .clone()
        .with_context(|| format!("project {id} has no generation"))?;
    Ok((stored, generation))
}

/// Write `row`, or none if it can't make any key readable.
fn put(txn: &WriteTxn, project_id: &str, row: &AccessRow) -> Result<()> {
    let mut table = txn.open_table(ACCESS_MAPS)?;
    let private =
        row.current.is_all_private() && row.next.as_ref().is_none_or(|n| n.map.is_all_private());
    if private {
        table.remove(project_id)?;
    } else {
        table.insert(project_id, serde_json::to_vec(row)?.as_slice())?;
    }
    Ok(())
}

fn stored_row(txn: &WriteTxn, project_id: &str) -> Result<Option<Vec<u8>>> {
    let table = txn.open_table(ACCESS_MAPS)?;
    Ok(table.get(project_id)?.map(|v| v.value().to_vec()))
}

impl Store {
    /// The project's access map in force; all private when it has none or is gone. **On an error
    /// serve nothing**: a row that can't be read says nothing about who may read what.
    pub fn project_access_map(&self, project_id: &str) -> Result<AccessMap> {
        // One transaction: a version read apart from the row could pair it with another's map.
        let txn = self.db.begin_read()?;
        let project: Project = match txn.open_table(PROJECTS)?.get(project_id)? {
            Some(v) => serde_json::from_slice(v.value())?,
            None => return Ok(AccessMap::default()),
        };
        match txn.open_table(ACCESS_MAPS)?.get(project_id)? {
            Some(v) => Ok(AccessRow::decode(v.value(), project_id)?.in_force(&project)),
            None => Ok(AccessMap::default()),
        }
    }

    /// Before a deploy moves the project to `version`: stage that version's `map`. An error must
    /// refuse the deploy.
    pub fn stage_access(&self, project: &Project, version: u64, map: &AccessMap) -> Result<()> {
        self.stage(project, version, |_| map.clone())
    }

    /// Before a rollback to `version`, whose tree carries `map`: stage what both it and the map in
    /// force allow, so that not even the commit point widens anything.
    pub fn stage_rollback_access(
        &self,
        project: &Project,
        version: u64,
        map: &AccessMap,
    ) -> Result<()> {
        self.stage(project, version, |in_force| in_force.narrow(map))
    }

    fn stage(
        &self,
        project: &Project,
        version: u64,
        next: impl FnOnce(&AccessMap) -> AccessMap,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        let (stored, generation) = same_project(&txn, project)?;
        let current = match stored_row(&txn, &project.id)? {
            None => AccessMap::default(),
            Some(bytes) => match AccessRow::decode(&bytes, &project.id) {
                Ok(row) => row.in_force(&stored),
                // Nothing was served under it, so private is what it was; and a deploy must be
                // able to replace it.
                Err(e) => {
                    tracing::error!(project_id = %project.id, error = format!("{e:#}"),
                        "undecodable access map replaced: all private until the commit point");
                    AccessMap::default()
                }
            },
        };
        let map = next(&current);
        let row = AccessRow {
            generation,
            current,
            next: Some(Staged { version, map }),
        };
        put(&txn, &project.id, &row)?;
        txn.commit()
    }

    /// Before an activation without a map of its own moves the version: make the map in force the
    /// current one, whatever version the project is on. An error must refuse the activation.
    pub fn settle_access(&self, project: &Project) -> Result<()> {
        let txn = self.db.begin_write()?;
        let (stored, generation) = same_project(&txn, project)?;
        let Some(bytes) = stored_row(&txn, &project.id)? else {
            return Ok(());
        };
        // Undecodable serves nothing at any version: left for the next deploy to replace.
        let Ok(row) = AccessRow::decode(&bytes, &project.id) else {
            return Ok(());
        };
        if row.next.is_none() {
            return Ok(());
        }
        let row = AccessRow {
            generation,
            current: row.in_force(&stored),
            next: None,
        };
        put(&txn, &project.id, &row)?;
        txn.commit()
    }

    /// The activation of `version` is past its commit point: its staged map alone is in force.
    /// Nothing staged for it: nothing to do.
    pub fn commit_access(&self, project: &Project, version: u64) -> Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        if self
            .access_commit_fault
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("injected access-map commit failure");
        }
        self.end_stage(project, version, |_, staged| staged)
    }

    /// The activation of `version` was refused and the project is back on its old version: drop
    /// the map staged for it. Best effort, as the version already keeps it out of force.
    pub fn unstage_access(&self, project: &Project, version: u64) -> Result<()> {
        self.end_stage(project, version, |current, _| current)
    }

    fn end_stage(
        &self,
        project: &Project,
        version: u64,
        keep: impl FnOnce(AccessMap, AccessMap) -> AccessMap,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        let (_, generation) = same_project(&txn, project)?;
        let Some(bytes) = stored_row(&txn, &project.id)? else {
            return Ok(());
        };
        let row = AccessRow::decode(&bytes, &project.id)?;
        if row.generation != generation {
            return Ok(());
        }
        let Some(next) = row.next.filter(|n| n.version == version) else {
            return Ok(());
        };
        let row = AccessRow {
            generation,
            current: keep(row.current, next.map),
            next: None,
        };
        put(&txn, &project.id, &row)?;
        txn.commit()
    }

    /// Drop the project's access map (teardown).
    pub fn delete_project_access_map(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = txn.open_table(ACCESS_MAPS)?.remove(project_id)?.is_some();
        txn.commit()?;
        Ok(existed)
    }

    /// Test-only: while `on`, [`Self::commit_access`] fails.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_access_commits(&self, on: bool) {
        self.access_commit_fault
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test-only: the row as stored.
    #[cfg(any(test, feature = "test-support"))]
    pub fn access_map_row(&self, project_id: &str) -> Result<Option<Vec<u8>>> {
        stored_row(&self.db.begin_write()?, project_id)
    }

    /// Test-only: plant a raw row (one that doesn't decode, or that a delete left behind).
    #[cfg(any(test, feature = "test-support"))]
    pub fn plant_access_map_row(&self, project_id: &str, bytes: &[u8]) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(ACCESS_MAPS)?.insert(project_id, bytes)?;
        txn.commit()
    }
}
