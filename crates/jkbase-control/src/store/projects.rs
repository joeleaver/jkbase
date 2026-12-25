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
    /// Random 128-bit identity of this INCARNATION of the slug (hex), store-owned: minted when
    /// the row is first written (backfilled at [`Store::open`] for rows from before
    /// generations), and never taken from the caller — no write can change it. A delete drops
    /// it with the row, so a recreated slug always gets a fresh one. Build caches are stamped
    /// with it and dropped on mismatch (P0-BC-1, design §6.2): a cache must never cross a
    /// delete/recreate of its slug. Read it through [`Store::project_generation`], never from a
    /// cached copy of the row. On a copy read from the store it is also the incarnation that
    /// copy came from: [`Store::update_project`] compares it and refuses a write onto any other
    /// incarnation (or onto a deleted row).
    /// `#[serde(default)]` + skipped when absent: a legacy row reads back `None`, and an older
    /// binary ignores the key (its rewrite drops it → re-minted here → caches go cold: safe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// The tenant opted in (billed) to off-host backups of what isn't always backed up: today,
    /// server apps' data disks. Managed databases, the local object store and the control store
    /// are backed up regardless. Store-owned like `generation`: only
    /// [`Store::set_project_offsite_backup`] (platform admin) changes it; a new row starts
    /// opted out and [`Store::update_project`] keeps the stored value, so a whole-row write
    /// from a copy read before the admin's change can't revert it.
    #[serde(default)]
    pub offsite_backup: bool,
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
    /// When this row took its address on its island, on the writing host's monotonic clock
    /// (`crate::host_clock`): [`Store::allocate_vm`] and every [`Store::reassign_vm`] stamp it.
    /// The address's identity over time, for services that take a source address as a VM's word:
    /// mail attestation binds its tickets to it and refuses a socket that last heard from the
    /// address before it (`crate::mail::attest`), since that was the previous holder. `None` = a
    /// row from before the stamp (a wall-clock `allocated_ms` it may still carry is ignored).
    #[serde(default)]
    pub held_since: Option<crate::host_clock::HeldSince>,
}

fn default_state() -> ProjectState {
    ProjectState::Stopped
}

/// A fresh project generation: 128 random bits, hex.
pub(super) fn mint_generation() -> String {
    use argon2::password_hash::rand_core::{OsRng, RngCore};
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Why [`Store::update_project`] refused a write. Carried inside the `anyhow::Error` (test with
/// [`is_project_write_conflict`]); the right response is to drop the write, never to retry it
/// as a create: the project the caller read is gone, and its slug may now be someone else's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectWriteConflict {
    /// The row was deleted after the caller read it.
    Deleted { id: String },
    /// The row is a different incarnation (deleted and re-registered, possibly by another
    /// tenant), or the caller's copy carries no or a wrong generation.
    Superseded { id: String },
}

impl std::fmt::Display for ProjectWriteConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Deleted { id } => write!(f, "project '{id}' was deleted; update dropped"),
            Self::Superseded { id } => write!(
                f,
                "project '{id}' was replaced by a new incarnation; update dropped"
            ),
        }
    }
}

impl std::error::Error for ProjectWriteConflict {}

/// Whether `e` is a [`ProjectWriteConflict`] refusal (as opposed to a store failure).
pub fn is_project_write_conflict(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ProjectWriteConflict>().is_some()
}

/// Why [`Store::create_project`] refused: the slug is taken — a row for it already exists, or a
/// delete tombstone still reserves it. Carried inside the `anyhow::Error` (test with
/// [`is_project_exists`]); the existing row or tombstone is left untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectExists {
    pub id: String,
}

impl std::fmt::Display for ProjectExists {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "project '{}' already exists", self.id)
    }
}

impl std::error::Error for ProjectExists {}

/// Whether `e` is a [`ProjectExists`] refusal (as opposed to a store failure).
pub fn is_project_exists(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ProjectExists>().is_some()
}

/// Give every legacy row (from before generations) one, inside the caller's write txn. Run at
/// [`Store::open`], before any copy of a row can be read, so every copy a caller holds carries
/// its incarnation and [`Store::update_project`]'s comparison is exact. A row that won't decode
/// is left as it is (and logged): it is unreadable anyway, and open must not fail on it.
pub(super) fn backfill_generations(txn: &redb::WriteTransaction) -> Result<usize> {
    let mut table = txn.open_table(PROJECTS)?;
    let mut legacy = Vec::new();
    for entry in table.iter()? {
        let (k, v) = entry?;
        match serde_json::from_slice::<Project>(v.value()) {
            Ok(p) if p.generation.is_none() => legacy.push(p),
            Ok(_) => {}
            Err(e) => tracing::warn!(project = %k.value(), error = %e,
                "undecodable project row; no generation backfilled"),
        }
    }
    for mut p in legacy.iter().cloned() {
        p.generation = Some(mint_generation());
        let data = serde_json::to_vec(&p)?;
        table.insert(p.id.as_str(), data.as_slice())?;
    }
    Ok(legacy.len())
}

impl Store {
    /// Register `project` as a NEW incarnation of its slug: insert-only, with a freshly minted
    /// generation (the caller's `generation` is ignored, so a hand-built copy can never forge
    /// it; likewise its `offsite_backup`, which starts off). Refuses ([`ProjectExists`]) when
    /// the id is taken: by a live row — an upsert would keep the old incarnation's generation
    /// and hand its build caches to whoever re-registered the slug — or by a delete tombstone
    /// whose cleanup hasn't finished (see `tombstones`), so the next owner can't inherit the
    /// leftovers. A read-modify-write of an existing row goes
    /// through [`Self::update_project`] instead. Both checks + the insert in one write txn: a
    /// concurrent delete or registration can't slip between check and write.
    pub fn create_project(&self, project: &Project) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let id = project.id.as_str();
            let tombstoned = txn.open_table(PROJECT_TOMBSTONES)?.get(id)?.is_some();
            let mut table = txn.open_table(PROJECTS)?;
            if tombstoned || table.get(id)?.is_some() {
                let id = project.id.clone();
                return Err(ProjectExists { id }.into());
            }
            let mut row = project.clone();
            row.generation = Some(mint_generation());
            row.offsite_backup = false;
            let data = serde_json::to_vec(&row)?;
            table.insert(project.id.as_str(), data.as_slice())?;
            project_owners::add_in(&txn, &row)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Write back a copy of an existing row, as a compare-and-swap on its generation: in one
    /// write txn, refuse ([`ProjectWriteConflict`]) when the row is gone or is not the
    /// incarnation the copy was read from. Without it a whole-row write from a stale copy
    /// (wake, hibernate and the boot reconcile all read, then write) that lands after tenant A
    /// deletes the slug and B re-registers it would keep B's generation but restore A's
    /// `tenant_id` — handing A the slug — and one landing after a plain delete would resurrect
    /// the row. Callers drop a refused write; they never recreate the project. A write the
    /// project's served deployment no longer matches (needs-redeploy, or a moved
    /// `current_version`) drops it too; the caller resyncs the in-memory table.
    pub fn update_project(&self, project: &Project) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(PROJECTS)?;
            let stored = match table.get(project.id.as_str())? {
                Some(data) => serde_json::from_slice::<Project>(data.value())?,
                None => {
                    let id = project.id.clone();
                    return Err(ProjectWriteConflict::Deleted { id }.into());
                }
            };
            // Both `None` only for a legacy row written behind `open`'s backfill (never in
            // production): the copy then matches the only incarnation there has been.
            if stored.generation != project.generation {
                let id = project.id.clone();
                return Err(ProjectWriteConflict::Superseded { id }.into());
            }
            // Ownership never moves through a whole-row write: no caller transfers a project,
            // and the owner-keyed state (the off-host backup ledger, [`PROJECTS_BY_OWNER`])
            // would be left under the old owner. A transfer would need its own operation.
            anyhow::ensure!(
                stored.tenant_id == project.tenant_id,
                "project '{}': update_project cannot change its tenant",
                project.id
            );
            // Store-owned: the copy's value may predate the admin's last change.
            let mut row = project.clone();
            row.offsite_backup = stored.offsite_backup;
            let data = serde_json::to_vec(&row)?;
            table.insert(project.id.as_str(), data.as_slice())?;
        }
        // A served deployment the new row no longer serves (needs-redeploy, or `current_version`
        // moved) goes in this transaction, so no reader sees the two disagree.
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
        txn.commit()?;
        Ok(())
    }

    /// Set the off-host backup opt-in ([`Project::offsite_backup`]) on the row as stored, in
    /// one write transaction (never from a cached copy). `false` if the project doesn't exist.
    pub fn set_project_offsite_backup(&self, id: &str, enabled: bool) -> Result<bool> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(PROJECTS)?;
            let mut row = match table.get(id)? {
                Some(data) => serde_json::from_slice::<Project>(data.value())?,
                None => return Ok(false),
            };
            row.offsite_backup = enabled;
            table.insert(id, serde_json::to_vec(&row)?.as_slice())?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// The project's current generation (see [`Project::generation`]), or `None` if it doesn't
    /// exist. A read txn in the common case; a row without one (written behind `open`'s
    /// backfill) gets one minted in a write txn that re-reads first, so concurrent first
    /// readers all see the same value. `None` must never be treated as a generation: a missing
    /// project matches nothing.
    pub fn project_generation(&self, id: &str) -> Result<Option<String>> {
        {
            let txn = self.db.begin_read()?;
            let table = txn.open_table(PROJECTS)?;
            let Some(data) = table.get(id)? else {
                return Ok(None);
            };
            if let Some(g) = serde_json::from_slice::<Project>(data.value())?.generation {
                return Ok(Some(g));
            }
        }
        let txn = self.db.begin_write()?;
        let generation = {
            let mut table = txn.open_table(PROJECTS)?;
            let mut row = match table.get(id)? {
                Some(data) => serde_json::from_slice::<Project>(data.value())?,
                None => return Ok(None),
            };
            match row.generation.clone() {
                Some(g) => g,
                None => {
                    let g = mint_generation();
                    row.generation = Some(g.clone());
                    let data = serde_json::to_vec(&row)?;
                    table.insert(id, data.as_slice())?;
                    g
                }
            }
        };
        txn.commit()?;
        Ok(Some(generation))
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
        let removed = {
            let mut table = txn.open_table(PROJECTS)?;
            let row = table.remove(id)?;
            row.map(|v| serde_json::from_slice::<Project>(v.value()))
                .transpose()?
        };
        let existed = removed.is_some();
        if let Some(project) = removed {
            backup_catalogue::retire_in(&txn, id, None)?;
            backup_ledger::retire_named_in(&txn, &project)?;
            project_owners::remove_in(&txn, &project)?;
            db_incarnation::forget_in(&txn, id)?;
            db_restores::forget_in(&txn, id)?;
        }
        txn.open_table(SERVED_DEPLOYMENTS)?.remove(id)?;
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

    /// Take `project_id`'s address from it, for a VM that is proven dead. Nobody but
    /// the same customer's same VM gets the slot until [`Store::release_slot`]: it is retired in the
    /// same transaction.
    pub fn remove_vm_allocation(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let removed: Option<VmAllocation> = {
            let mut table = txn.open_table(VM_ALLOCATIONS)?;
            let row = table.remove(project_id)?;
            row.map(|v| serde_json::from_slice(v.value())).transpose()?
        };
        if let Some(alloc) = &removed {
            vm_slots::retire_in(&txn, alloc)?;
        }
        txn.commit()?;
        Ok(removed.is_some())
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

    /// The ids of every snapshot record, WITHOUT parsing the records — so one unparseable record
    /// can't hide the rest from a caller that has to visit them all (the boot migration that
    /// retires legacy-layout snapshots).
    pub fn list_snapshot_ids(&self) -> Result<Vec<String>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SNAPSHOTS)?;
        let mut ids = Vec::new();
        for entry in table.iter()? {
            let (key, _value) = entry?;
            ids.push(key.value().to_string());
        }
        Ok(ids)
    }

    /// Remove the project's snapshot record and return it, in ONE write transaction: the record
    /// is gone the moment this returns `Ok`, so whatever the caller does next with it can happen
    /// at most once. This is how a wake makes a snapshot single-use — the guest it resumes (or
    /// the cold boot over the same data disk) runs only after its record no longer exists.
    ///
    /// A record that can't be parsed could never be restored; it is removed all the same and
    /// reported as absent (a cold boot), rather than wedging every wake on the parse error.
    pub fn take_snapshot_meta(&self, project_id: &str) -> Result<Option<SnapshotMeta>> {
        let txn = self.db.begin_write()?;
        let taken = {
            let mut table = txn.open_table(SNAPSHOTS)?;
            let removed = table.remove(project_id)?;
            removed.map(|data| serde_json::from_slice::<SnapshotMeta>(data.value()))
        };
        txn.commit()?;
        match taken {
            None => Ok(None),
            Some(Ok(meta)) => Ok(Some(meta)),
            Some(Err(e)) => {
                tracing::warn!(project = %project_id, error = %e, "unparseable snapshot record removed");
                Ok(None)
            }
        }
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
