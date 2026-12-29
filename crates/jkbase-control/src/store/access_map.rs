//! Each project's access map in force: who may read its stored files
//! (docs/static-edge-cdn-design.md Part B, "When the map changes").
//!
//! **Invariant: no failure widens it, and neither does a rollback.** The row says what holds on
//! either side of every step of an activation:
//!
//! - [`Store::stage_access`], before `live` moves, puts the new version's map beside the one in
//!   force. From then on a key has a class only where BOTH give it, whichever of the two versions
//!   the project is on. `live` and `current_version` can't move together, so narrowing any later
//!   would leave the old, wider map over the new tree if the server died between the two.
//! - [`Store::record_served_deployment`], at the commit point, puts the new map alone in force, in
//!   the transaction that records the activation. Until then, whatever fails leaves the narrower.
//! - [`Store::unstage_access`], once a refused activation is undone, gives the old map back.
//! - A rollback stages only what the map in force already allows ([`Store::stage_rollback_access`]).
//! - An activation that brings no map of its own (a schema push) stages the one in force for its
//!   version ([`Store::stage_same_access`]).
//!
//! **A map is bound to the activation that set it**, by the id in the project's served-deployment
//! row (`served_deployments`), not only to its version. An older server moves versions without
//! touching this row, and can come back to one named here after a deploy that closed files. But each
//! of its activations replaces that id, and one it didn't finish removes it. So the map is in force
//! only while the stored id is the one it names, **never on none**: after an older server, a
//! project it activated is private until this server deploys it. Hence too a map can't come back
//! with a version alone; a version the row doesn't name is private besides.
//!
//! Servers from before that table existed (#191, 2026-12-17) don't touch the id, so this doesn't cover
//! a downgrade to one: deploy every project with public or signed files again after it.
//!
//! The row is bound to the project's generation, so a recreated slug starts private. No row: every
//! key is private.

use super::*;
use jkbase_common::config::AccessMap;
use sha2::{Digest, Sha256};

/// Changes with whatever may change a project's access map in force: an activation, even one that
/// brings the same map back, a staged map, a version, a new incarnation. Two equal ones are of the
/// same map.
pub type AccessStamp = [u8; 32];

/// A project's access map in force, and what tells whether it still is.
pub struct ProjectAccess {
    pub map: AccessMap,
    pub stamp: AccessStamp,
}

/// All the map in force depends on, read in one transaction: a version read apart from the row
/// could pair it with another's map.
struct Stored {
    project: Project,
    activation: Option<String>,
    row: Option<Vec<u8>>,
}

impl Stored {
    fn stamp(&self) -> Result<AccessStamp> {
        let of = (
            &self.project.generation,
            self.project.current_version,
            &self.activation,
            self.row.is_some(),
        );
        let mut hash = Sha256::new_with_prefix(serde_json::to_vec(&of)?);
        hash.update(self.row.as_deref().unwrap_or_default());
        Ok(hash.finalize().into())
    }
}

/// Unknown fields refuse the row: what a newer server added may be a restriction.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccessRow {
    generation: String,
    /// The served-deployment row's id when this was written: of the activation that committed
    /// `current`, or whatever was there at the first staging.
    activation: String,
    /// The version `current` is for: committed at it, or in force at it when `next` was staged.
    version: Option<u64>,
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

    /// Whether this row speaks for `project`, whose served-deployment row carries `activation`;
    /// both read in the transaction this row was.
    fn holds(&self, project: &Project, activation: Option<&str>) -> bool {
        project.generation.as_ref() == Some(&self.generation)
            && activation == Some(self.activation.as_str())
            && (project.current_version == self.version
                || (self.next.as_ref()).is_some_and(|n| project.current_version == Some(n.version)))
    }

    fn in_force(self, project: &Project, activation: Option<&str>) -> AccessMap {
        if !self.holds(project, activation) {
            return AccessMap::default();
        }
        match self.next {
            Some(n) => self.current.narrow(&n.map),
            None => self.current,
        }
    }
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

/// `project` commits `entry`, whose id replaces the one now stored: put the map staged for it in
/// force under the new id. Anything else the row says stays under the old id, and so ends here.
pub(super) fn commit_in(txn: &WriteTxn, project: &Project, entry: &ServedDeployment) -> Result<()> {
    let Some(bytes) = stored_row(txn, &project.id)? else {
        return Ok(());
    };
    let row = AccessRow::decode(&bytes, &project.id)?;
    let activation = served_deployments::id_in(txn, &project.id)?;
    if !row.holds(project, activation.as_deref()) {
        return Ok(());
    }
    let Some(next) = row.next.filter(|n| n.version == entry.version) else {
        return Ok(());
    };
    let row = AccessRow {
        generation: row.generation,
        activation: entry.deployment_id.clone(),
        version: Some(next.version),
        current: next.map,
        next: None,
    };
    put(txn, &project.id, &row)
}

impl Store {
    /// The project's access map in force; all private when it has none or is gone. **On an error
    /// serve nothing**: a row that can't be read says nothing about who may read what.
    pub fn project_access_map(&self, project_id: &str) -> Result<AccessMap> {
        let access = self.project_access(project_id)?;
        Ok(access.map(|a| a.map).unwrap_or_default())
    }

    /// [`project_access_map`](Self::project_access_map) with its stamp; `None` when there is no
    /// such project.
    pub fn project_access(&self, project_id: &str) -> Result<Option<ProjectAccess>> {
        let Some(stored) = self.stored_access(project_id)? else {
            return Ok(None);
        };
        let stamp = stored.stamp()?;
        let map = match stored.row {
            Some(row) => AccessRow::decode(&row, project_id)?
                .in_force(&stored.project, stored.activation.as_deref()),
            None => AccessMap::default(),
        };
        Ok(Some(ProjectAccess { map, stamp }))
    }

    /// The stamp alone: the map, which can be large, is not decoded.
    pub fn project_access_stamp(&self, project_id: &str) -> Result<Option<AccessStamp>> {
        (self.stored_access(project_id)?)
            .map(|stored| stored.stamp())
            .transpose()
    }

    fn stored_access(&self, project_id: &str) -> Result<Option<Stored>> {
        let txn = self.db.begin_read()?;
        let project = match txn.open_table(PROJECTS)?.get(project_id)? {
            Some(v) => serde_json::from_slice(v.value())?,
            None => return Ok(None),
        };
        let maps = txn.open_table(ACCESS_MAPS)?;
        let row = maps.get(project_id)?.map(|v| v.value().to_vec());
        Ok(Some(Stored {
            project,
            activation: served_deployments::id_in(&txn, project_id)?,
            row,
        }))
    }

    /// Before a deploy moves `live` to `version`: stage that version's `map`, which narrows the one
    /// in force from here on. What it closes is purged from the CDN. An error must refuse the deploy.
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
        let write = self.cdn_write()?;
        let txn = write.store();
        let stored = project_writes::stored_in(txn, project)?;
        let generation = (stored.generation.clone())
            .with_context(|| format!("project {} has no generation", project.id))?;
        let activation = served_deployments::id_in(txn, &project.id)?;
        // Whether the CDN may hold files that a map other than `current` let out.
        let mut unknown = false;
        let current = match stored_row(txn, &project.id)? {
            None => AccessMap::default(),
            Some(bytes) => match AccessRow::decode(&bytes, &project.id) {
                Ok(row) => {
                    unknown = !row.holds(&stored, activation.as_deref());
                    row.in_force(&stored, activation.as_deref())
                }
                // Nothing was served under it, so private is what it was; and a deploy must be
                // able to replace it.
                Err(e) => {
                    tracing::error!(project_id = %project.id, error = format!("{e:#}"),
                        "undecodable access map replaced: all private until the commit point");
                    unknown = true;
                    AccessMap::default()
                }
            },
        };
        let map = next(&current);
        let closes = unknown || current.narrow(&map) != current;
        // The first activation has no id yet, and one an older server removed is not to be reused.
        let activation = served_deployments::ensure_id_in(txn, &project.id)?;
        let row = AccessRow {
            generation,
            activation,
            version: stored.current_version,
            current,
            next: Some(Staged { version, map }),
        };
        put(txn, &project.id, &row)?;
        // With the change or not at all: a crash in between would leave closed files in the cache.
        let zone = (txn
            .open_table(CDN_ZONE_OF_PROJECT)?
            .get(project.id.as_str())?)
        .map(|z| z.value());
        match zone.filter(|_| closes) {
            Some(zone) => {
                cdn_purges::add_in(txn, zone, CdnPurge::Everything)?;
                write.commit()?;
                self.cdn_fetches.outdate(&project.id, &CdnPurge::Everything);
                self.cdn_fetches.purges.notify_one();
                Ok(())
            }
            None => write.commit_uncounted(),
        }
    }

    /// Before an activation without a map of its own moves the project to `version`: carry the map
    /// in force over to it. An error must refuse the activation.
    pub fn stage_same_access(&self, project: &Project, version: u64) -> Result<()> {
        self.stage(project, version, AccessMap::clone)
    }

    /// The activation of `version` was refused, and `live`, the version and the slow set are back:
    /// drop the map staged for it, which gives the old one back. Failed, the narrower of the two
    /// stays until the next deploy.
    pub fn unstage_access(&self, project: &Project, version: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        let stored = project_writes::stored_in(&txn, project)?;
        let Some(bytes) = stored_row(&txn, &project.id)? else {
            return Ok(());
        };
        let mut row = AccessRow::decode(&bytes, &project.id)?;
        if stored.generation.as_ref() != Some(&row.generation)
            || row.next.take_if(|n| n.version == version).is_none()
        {
            return Ok(());
        }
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
