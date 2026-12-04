//! Projects, their VM allocations and their hibernation snapshots.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectState {
    Active,
    Stopped,
    Hibernated,
    /// Registered, but its deployable artifacts (content image / hosting content,
    /// and any snapshot) are gone — so it can never wake. Set by the boot reconcile
    /// and the wake gate; cleared by a successful (re)deploy. The proxy serves a
    /// clear "needs redeploy" instead of looping on "starting up".
    #[serde(rename = "needs_redeploy")]
    NeedsRedeploy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub project_id: String,
    pub snapshot_path: String,
    pub mem_file_path: String,
    pub created_at: u64,
    pub vcpu_count: u32,
    pub mem_size_mib: u32,
    /// sha256 of the content-addressed base rootfs (`base-rootfs/<hash>.ext4`) the VM was
    /// ACTUALLY running when snapshotted (cold boot = the current hash; a restored VM = the
    /// hash it restored against, NOT the process's current hash). The restore is byte-correct
    /// ONLY against that exact blob; a redeploy that ships a new agent mints a NEW hash/blob
    /// alongside the old, so this pins the restore to the bytes its guest RAM expects. `None`
    /// for legacy records written before content-addressing — the wake path treats those as
    /// non-restorable (fail open to cold boot).
    #[serde(default)]
    pub base_rootfs_hash: Option<String>,
    /// `project.current_version` at hibernate. The metadata image (`content-images/{id}.ext4`,
    /// carrying secrets + routes), the app layer, and the baselayers are ALL rebuilt/repinned
    /// per deploy and snapshot-baked by fixed path — so a single equality check vs the project's
    /// current version gates restore on all of them at once: version drift ⇒ fail open to a cold
    /// boot (which re-injects current secrets) and clears the stale snapshot. `None` = legacy.
    #[serde(default)]
    pub deployment_version: Option<u64>,
    // NB: the two fields above are `#[serde(default)] Option` and the SNAPSHOTS table is encoded
    // with serde_json (self-describing, no `deny_unknown_fields`) — so a legacy record reads back
    // as `None` AND an older binary ignores these unknown keys on rollback. That back/forward
    // compatibility is load-bearing: switching this table to bincode/postcard would silently
    // reintroduce the brick (a trailing Option EOFs on legacy reads).
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub tenant_id: Option<String>,
    pub current_version: Option<u64>,
    #[serde(default = "default_state")]
    pub state: ProjectState,
    pub vm_ip: Option<String>,
    #[serde(default)]
    pub domains: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmAllocation {
    pub project_id: String,
    pub ip: String,
    pub tap_device: String,
    pub mac: String,
    /// The cluster host that currently owns/runs this VM (`HostRecord.host_id`).
    /// Empty for single-node allocations and for records written before HA P0; the
    /// leader's placement (P3) populates it. `#[serde(default)]` so pre-HA records
    /// deserialize unchanged.
    #[serde(default)]
    pub host_id: String,
    /// Monotonic placement epoch, bumped each time the leader (re)assigns this VM to
    /// a host. The single-writer safety core (P2): a host self-terminates its
    /// Firecracker before any survivor attaches once its held epoch goes stale. 0 for
    /// single-node / pre-HA records.
    #[serde(default)]
    pub placement_epoch: u64,
}

fn default_state() -> ProjectState {
    ProjectState::Stopped
}

impl Store {
    pub fn create_project(&self, project: &Project) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(PROJECTS)?;
            let data = serde_json::to_vec(project)?;
            table.insert(project.id.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Register a NEW project: insert iff no project row AND no delete tombstone exists for
    /// its id, checked in the same write transaction as the insert (so a concurrent delete or
    /// registration can't slip between check and write). `false` = the id is taken — by a live
    /// project, or by a deleted one whose cleanup hasn't finished (see `tombstones`).
    pub fn register_project(&self, project: &Project) -> Result<bool> {
        let txn = self.db.begin_write()?;
        {
            let tombs = txn.open_table(PROJECT_TOMBSTONES)?;
            if tombs.get(project.id.as_str())?.is_some() {
                return Ok(false);
            }
            let mut table = txn.open_table(PROJECTS)?;
            if table.get(project.id.as_str())?.is_some() {
                return Ok(false);
            }
            let data = serde_json::to_vec(project)?;
            table.insert(project.id.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// True if `id` is a live project owned by `tenant_id`, read inside `txn` — for writes that
    /// must not outlive the project (a domain claim racing a delete): decided in the same
    /// transaction as the write, so no delete can commit in between. A tombstoned id has no row,
    /// and a re-registered one has its new owner, so either reads `false`.
    pub(super) fn project_owned_in(
        txn: &redb::WriteTransaction,
        id: &str,
        tenant_id: &str,
    ) -> Result<bool> {
        let table = txn.open_table(PROJECTS)?;
        let Some(data) = table.get(id)? else {
            return Ok(false);
        };
        let p: Project = serde_json::from_slice(data.value())?;
        Ok(p.tenant_id.as_deref() == Some(tenant_id))
    }

    /// True if `id` can't be registered: a live project or a pending-delete tombstone holds it.
    pub fn project_id_taken(&self, id: &str) -> Result<bool> {
        let txn = self.db.begin_read()?;
        Ok(txn.open_table(PROJECTS)?.get(id)?.is_some()
            || txn.open_table(PROJECT_TOMBSTONES)?.get(id)?.is_some())
    }

    pub fn get_project(&self, id: &str) -> Result<Option<Project>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECTS)?;
        match table.get(id)? {
            Some(data) => {
                let project: Project = serde_json::from_slice(data.value())?;
                Ok(Some(project))
            }
            None => Ok(None),
        }
    }

    pub fn update_project(&self, project: &Project) -> Result<()> {
        self.create_project(project)
    }

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(PROJECTS)?;
        let mut projects = Vec::new();
        for entry in table.iter()? {
            let (_key, value) = entry?;
            let project: Project = serde_json::from_slice(value.value())?;
            projects.push(project);
        }
        Ok(projects)
    }

    /// Remove the row only, leaving no tombstone. The tenant-facing delete must use
    /// [`Store::tombstone_project`] instead, so the id stays unregistrable until its cleanup
    /// has succeeded.
    pub fn delete_project(&self, id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(PROJECTS)?;
            table.remove(id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    pub fn save_vm_allocation(&self, alloc: &VmAllocation) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(VM_ALLOCATIONS)?;
            let data = serde_json::to_vec(alloc)?;
            table.insert(alloc.project_id.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_vm_allocation(&self, project_id: &str) -> Result<Option<VmAllocation>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(VM_ALLOCATIONS)?;
        match table.get(project_id)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    pub fn list_vm_allocations(&self) -> Result<Vec<VmAllocation>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(VM_ALLOCATIONS)?;
        let mut allocs = Vec::new();
        for entry in table.iter()? {
            let (_key, value) = entry?;
            let alloc: VmAllocation = serde_json::from_slice(value.value())?;
            allocs.push(alloc);
        }
        Ok(allocs)
    }

    pub fn remove_vm_allocation(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(VM_ALLOCATIONS)?;
            table.remove(project_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    // -- Snapshots --

    pub fn save_snapshot_meta(&self, meta: &SnapshotMeta) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(SNAPSHOTS)?;
            let data = serde_json::to_vec(meta)?;
            table.insert(meta.project_id.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_snapshot_meta(&self, project_id: &str) -> Result<Option<SnapshotMeta>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SNAPSHOTS)?;
        match table.get(project_id)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    /// Every snapshot record, across all projects. Used by the startup CAS-rootfs GC to
    /// build the set of base-rootfs blobs still referenced by a restorable snapshot, so it
    /// never reaps a blob a hibernated project needs to wake.
    pub fn list_snapshot_metas(&self) -> Result<Vec<SnapshotMeta>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SNAPSHOTS)?;
        let mut metas = Vec::new();
        for entry in table.iter()? {
            let (_key, value) = entry?;
            let meta: SnapshotMeta = serde_json::from_slice(value.value())?;
            metas.push(meta);
        }
        Ok(metas)
    }

    pub fn remove_snapshot_meta(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(SNAPSHOTS)?;
            table.remove(project_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }
}
