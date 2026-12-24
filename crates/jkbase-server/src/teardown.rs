//! Tearing VMs and projects down: full project teardown, dropping a
//! dedicated DB (and its sibling VM), and the force-stop path every failed lifecycle step falls
//! back to.

use crate::boot::Planes;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::handoff;
use crate::platform::{PlatformState, VmLifecycle, unix_now};
use crate::routes::forget_project;
use crate::tap::teardown_tap;
use crate::vm_identity::{VmRole, vm_id};
use crate::vm_lock::VmGuard;
use crate::vm_ops::{TEARDOWN_WAIT, vm_locks};
use crate::vm_retire::{release_hold, take_handle};
use crate::vm_runtime::reap_firecracker;
use anyhow::Result;
use jkbase_control::api::DbDropOutcome;
use jkbase_control::store::ProjectState;
use jkbase_orch::vm::VmInstance;
use jkbase_substrate::SubstrateError;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::info;

/// Fully reap a deleted project (the control plane's `DELETE /projects/{id}`): its VM, L4 ports and
/// database VM, with every on-disk artifact. Idempotent; every step runs even after one
/// fails, and any failure is returned so the control plane keeps the id tombstoned
/// (unregistrable) and retries — never reported as reaped while tenant state survives.
pub(crate) async fn handle_teardown(vm: &VmGuard, planes: &Planes) -> Result<()> {
    let (project_id, platform) = (vm.id(), &planes.platform);
    // The control plane took its hosts away before this got the lock: a boot at work since then may
    // have put them back.
    forget_project(planes, project_id).await;
    let mut errors = reap_vm(vm, platform).await?;
    free_l4_ports(&*platform.lock().await, project_id, &mut errors);
    // The project's other VMs, each under its own lock. Unconditional: a co-located or DB-less project
    // has none, so every step no-ops, and a project that toggled dedicated→colocated (or a half-built
    // dedicated deploy) may have left one behind.
    for role in VmRole::ALL {
        match role {
            VmRole::App => {} // the one reaped above
            VmRole::Db => note(
                &mut errors,
                "db vm",
                teardown_db_vm_sibling(project_id, platform).await,
            ),
        }
    }
    if !errors.is_empty() {
        anyhow::bail!("{}", errors.join("; "));
    }
    info!(project = %project_id, "project torn down");
    Ok(())
}

/// Reap the VM `vm` is the lock of: stop it, destroy its disk, free its lease, TAP and allocation,
/// drop its rows and artifacts. Returns the steps that failed. `Err`: its Firecracker survived, and
/// nothing past that was touched: the disk must not be destroyed under a live VM, as another project
/// could be handed its loop device.
async fn reap_vm(vm: &VmGuard, platform: &Arc<Mutex<PlatformState>>) -> Result<Vec<String>> {
    let id = vm.id();
    let mut errors: Vec<String> = Vec::new();
    let (handle, dd, data_dir) = {
        let mut plat = platform.lock().await;
        let handle = take_handle(&mut plat, vm);
        lease_from_copy(&mut plat, id);
        (handle, plat.data_disk.clone(), plat.data_dir.clone())
    };
    if let Some(mut handle) = handle {
        note(&mut errors, "vm stop", handle.stop().await);
    }
    // ANY Firecracker of this VM, including one a boot that panicked never recorded in `vms`.
    if let Err(e) = reap_firecracker(id).await {
        errors.push(format!(
            "firecracker: {e}; disk and allocation left for the retry"
        ));
        anyhow::bail!("{}", errors.join("; "));
    }
    // A Firecracker that somehow survived must not be re-adopted on a later start.
    handoff::remove(&data_dir.join("run"), id);
    // The lease goes last, so that nobody can attach a disk that is being destroyed.
    note(&mut errors, "data disk", dd.destroy(id).await);
    release_lease_or_keep(platform, id, &mut errors).await;
    // The TAP goes before the allocation: its name is the slot's, which the next VM may get.
    let alloc = platform.lock().await.store.get_vm_allocation(id);
    match alloc {
        Ok(Some(a)) => note(&mut errors, "tap", teardown_tap(&a.tap_device).await),
        Ok(None) => {}
        Err(e) => note::<(), _>(&mut errors, "vm allocation read", Err(e)),
    }
    {
        let mut plat = platform.lock().await;
        plat.vm_states.remove(id);
        plat.fc_stopping.remove(id);
        // A wake-failure backoff must not carry over to the next owner of the id.
        plat.wake_failures.remove(id);
        let r = plat.store.remove_snapshot_meta(id);
        note(&mut errors, "snapshot meta", r);
        let r = plat.store.remove_vm_allocation(id);
        note(&mut errors, "vm allocation", r);
    }
    // For a `.db` id the base-only trees (hosting, builds, git, buildcache) don't exist: no-ops.
    let r = remove_project_artifacts(&data_dir, id).await;
    note(&mut errors, "artifacts", r);
    Ok(errors)
}

/// Free the project's L4 public ports, quarantining each so a stale client of the torn-down tenant
/// can't later be admitted into a reused port's new owner [threat M1].
fn free_l4_ports(plat: &PlatformState, project_id: &str, errors: &mut Vec<String>) {
    match plat.store.list_port_allocations_for_project(project_id) {
        Ok(ports) => {
            for port in ports {
                let r = plat.store.quarantine_port(port.external_port, unix_now());
                note(errors, "l4 port quarantine", r);
            }
            let r = plat.store.remove_all_port_allocations(project_id);
            note(errors, "l4 port allocations", r);
        }
        // Leave the rows: removing them unquarantined would hand a stale client's port
        // straight to its next owner. The retry quarantines + frees them.
        Err(e) => note::<(), _>(errors, "l4 port allocations", Err(e)),
    }
    let r = plat.store.delete_l4_transit_secret(project_id);
    note(errors, "l4 transit secret", r);
}

/// A copy of a sleeping disk holds its lease, which whoever destroys the disk needs.
fn lease_from_copy(plat: &mut PlatformState, id: &str) {
    let token = plat.data_disk.copies().and_then(|c| c.take_lease(id));
    plat.disk_tokens.extend(token.map(|t| (id.to_string(), t)));
}

/// Release `id`'s data-disk lease, if this host holds one. On failure the token is put back,
/// so the retry releases it again — dropping it would leave the lease held with nothing left
/// to release it, and the next owner of the slug could never fence its disk.
async fn release_lease_or_keep(
    platform: &Mutex<PlatformState>,
    id: &str,
    errors: &mut Vec<String>,
) {
    let (token, ls) = {
        let mut plat = platform.lock().await;
        (plat.disk_tokens.remove(id), plat.lease.clone())
    };
    if let Some(token) = token
        && let Err(e) = ls.release(&token).await
    {
        errors.push(format!("data disk lease: {e}"));
        let mut plat = platform.lock().await;
        plat.disk_tokens.insert(id.to_string(), token);
    }
}

/// Record a failed teardown step (`step: error`) and carry on: every step runs regardless.
fn note<T, E: std::fmt::Display>(
    errors: &mut Vec<String>,
    step: &str,
    r: std::result::Result<T, E>,
) {
    if let Err(e) = r {
        errors.push(format!("{step}: {e}"));
    }
}

/// The tenant's explicit drop of its dedicated DB (`DELETE /projects/{id}/db/dedicated`): reaps the
/// sibling DB VM and its `{id}.db.img` disk. The app VM and its disk (where a co-located DB lives)
/// are never touched. `db` is the DB VM's lock.
///
/// Unlike project teardown, the project lives on and DB wakes (gateway / `*.db` edge / console /
/// backup executors) keep arriving. Destroying the disk under a boot that has fenced it but not yet
/// started Firecracker would let that FC boot on a freed loop device another project may since hold
/// (cross-tenant write). `db` keeps out deploys and wakes; the DISK LEASE is the backstop: the running
/// DB VM's, or one we acquire now (any fence in flight, such as that of a boot that panicked, holds it
/// ⇒ `LeaseHeld`).
///
/// Anything still mid-flight ⇒ `Busy` with nothing touched (retryable 409).
pub(crate) async fn reap_dedicated_db(
    project_id: &str,
    db: &VmGuard,
    platform: &Arc<Mutex<PlatformState>>,
) -> Result<DbDropOutcome> {
    let db_id = db.id();
    let leased_here = {
        let mut plat = platform.lock().await;
        let present = plat.vms.contains_key(db_id)
            || plat.store.get_vm_allocation(db_id)?.is_some()
            || plat.data_disk.exists(db_id).await.unwrap_or(false);
        if !present {
            return Ok(DbDropOutcome::NothingToDrop);
        }
        // A copy of the sleeping disk holds its lease. Neither that nor a running VM's token ⇒ take the
        // lease ourselves for the destroy, or stand down.
        let copies = plat.data_disk.copies().cloned();
        let by_copy = copies.as_ref().and_then(|c| c.take_lease(db_id));
        let token = if by_copy.is_some() || plat.disk_tokens.contains_key(db_id) {
            by_copy
        } else {
            let (ls, hid) = (plat.lease.clone(), plat.host_id.clone());
            match ls.acquire(db_id, &hid, DISK_LEASE_TTL).await {
                Ok(t) => Some(t),
                Err(SubstrateError::LeaseHeld { .. }) => {
                    return Ok(DbDropOutcome::Busy);
                }
                Err(e) => anyhow::bail!("lease acquire for {db_id}: {e}"),
            }
        };
        // The drop is certain now: record it, retiring the database's off-host backup item in
        // the same transaction (P0-CAT-2), BEFORE destroying anything. A crash after this
        // leaves no live item for a database that is gone; a copy taken before it is refused.
        if let Err(e) = plat.store.record_db_dropped(project_id) {
            // Nothing is dropped: the lease goes back to the copy, which goes on, or is let go.
            let rest = match (token, copies) {
                (Some(t), Some(c)) => c.keep(db_id, t),
                (t, _) => t,
            };
            if let Some(t) = rest {
                let _ = plat.lease.release(&t).await;
            }
            return Err(e.context(format!("recording the drop of {db_id}")));
        }
        info!(project = %project_id, db_vm = %db_id, "dropping dedicated DB VM + disk (tenant request)");
        // Kept like a running VM's: renewed until the disk is gone, then released.
        let leased_here = token.is_some();
        plat.disk_tokens
            .extend(token.map(|t| (db_id.to_string(), t)));
        leased_here
    };
    // On a failure the tenant retries the drop, which is idempotent.
    match reap_vm(db, platform).await {
        Ok(errors) if errors.is_empty() => Ok(DbDropOutcome::Dropped),
        Ok(errors) => anyhow::bail!("dropping {db_id}: {}", errors.join("; ")),
        Err(e) => {
            let mut errors = vec![format!("{e:#}")];
            if leased_here {
                release_lease_or_keep(platform, db_id, &mut errors).await;
            }
            anyhow::bail!("dropping {db_id}: {}", errors.join("; "));
        }
    }
}

/// Reap a deleted project's sibling DB VM (`{project_id}.db`), taking its lock while the caller
/// holds the app's. Safe for a project without one. `Err` lists every step that failed.
async fn teardown_db_vm_sibling(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
) -> Result<()> {
    let db_id = vm_id(project_id, VmRole::Db);
    let locks = vm_locks(platform).await;
    let Some(db) = locks.lock(&db_id, TEARDOWN_WAIT).await else {
        anyhow::bail!("{db_id} is busy; nothing torn down");
    };
    let errors = reap_vm(&db, platform).await?;
    if !errors.is_empty() {
        anyhow::bail!("{}", errors.join("; "));
    }
    Ok(())
}

/// Remove every per-project on-disk artifact (content image, data disk, snapshot,
/// run dir, hosting tree, build workspace + caches, git repo). Every path is attempted;
/// absent ones count as removed. `Err` lists each removal that failed — the caller must not
/// treat the id as reaped, since a survivor would be inherited by the next owner of the slug.
pub(crate) async fn remove_project_artifacts(
    data_dir: &Path,
    project_id: &str,
) -> std::result::Result<(), String> {
    let mut errors = Vec::new();
    let mut files = vec![
        data_dir
            .join("content-images")
            .join(format!("{project_id}.ext4")),
    ];
    // Data disk: legacy `.ext4` plus the loop-managed `.img` + its holder record.
    let disks = data_dir.join("data-disks");
    for f in [
        format!("{project_id}.ext4"),
        format!("{project_id}.img"),
        format!("{project_id}.holder"),
    ] {
        files.push(disks.join(f));
    }
    for path in files {
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    // `buildcache/{id}/` holds the per-(project,language) warm-cache images: purged so a
    // recreated same-name project can't inherit the prior tenant's cache (the project id IS
    // the slug). `git/{id}.git` is the push-to-deploy bare repo. `diagnostics/{id}/` holds the
    // agent watchdog's reports, which quote the tenant's console output.
    let mut dirs: Vec<PathBuf> = [
        "snapshots",
        "run",
        "hosting",
        "builds",
        "buildcache",
        "diagnostics",
    ]
    .iter()
    .map(|d| data_dir.join(d).join(project_id))
    .collect();
    dirs.push(data_dir.join("git").join(format!("{project_id}.git")));
    for path in dirs {
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// End a hibernation that can't complete (wedged agent, failed or late snapshot, a VM fenced
/// meanwhile): kill the VM and leave the project `Hibernated` without a snapshot, so that its next
/// request cold-boots. The caller holds the VM's lock, has dropped its routes and hands over the VM's
/// `handle`, if there was one. Best-effort: a step that fails doesn't strand the others.
pub(crate) async fn force_stop_and_cleanup(
    vm: &VmGuard,
    platform: &Mutex<PlatformState>,
    handle: Option<VmInstance>,
) {
    let id = vm.id();
    take_handle(&mut *platform.lock().await, vm);
    if let Some(mut handle) = handle
        && let Err(e) = handle.stop().await
    {
        tracing::error!(project = %id, error = %e, "force-stop: Firecracker not confirmed dead");
    }
    // ANY Firecracker of this VM, before its disk and TAP go: one without a handle, too.
    if let Err(e) = reap_firecracker(id).await {
        tracing::error!(project = %id, error = %e, "force-stop: reaping failed");
    }
    release_hold(platform, vm).await;

    // Without its TAP, startup's `cleanup_orphans` can't mistake a leaked process for a VM that is
    // reachable. A wake sets it up again.
    let alloc = platform.lock().await.store.get_vm_allocation(id);
    if let Ok(Some(a)) = alloc {
        let _ = teardown_tap(&a.tap_device).await;
    }

    let mut plat = platform.lock().await;
    // No stale or half-written snapshot for the next wake to restore.
    let _ = plat.store.remove_snapshot_meta(id);
    if let Ok(Some(mut proj)) = plat.store.get_project(id) {
        proj.state = ProjectState::Hibernated;
        let _ = plat.store.update_project(&proj);
    }
    // Last: a wake takes `Hibernated` for settled.
    plat.vm_states
        .insert(id.to_string(), VmLifecycle::Hibernated);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm_test_host::{Host, NO_TAP, project};
    use jkbase_control::store::VmAllocation;

    /// A deleted project leaves no VM behind, whatever its role: a leftover allocation or disk
    /// would be the next owner's of the id. A project whose id only looks like its VM's is not
    /// touched.
    #[tokio::test]
    async fn teardown_takes_every_vm_of_the_project_and_no_other() {
        let h = Host::new();
        let dir = &h.dir;
        let mut plat = h.plat().await;
        let store = plat.store.clone();
        store.create_project(&project("tdshop")).unwrap();
        let ours: Vec<_> = VmRole::ALL.iter().map(|r| vm_id("tdshop", *r)).collect();
        let other = "tdshop-db".to_string();
        let images = dir.path().join("content-images");
        std::fs::create_dir_all(&images).unwrap();
        let disks = dir.path().join("data-disks");
        for (n, id) in ours.iter().chain([&other]).enumerate() {
            let alloc = VmAllocation {
                project_id: id.clone(),
                ip: format!("172.16.0.{}", 200 + n),
                tap_device: NO_TAP.into(),
                mac: String::new(),
                host_id: String::new(),
                placement_epoch: 0,
                held_since: None,
            };
            store.save_vm_allocation(&alloc).unwrap();
            std::fs::write(images.join(format!("{id}.ext4")), b"x").unwrap();
            std::fs::write(disks.join(format!("{id}.img")), b"x").unwrap();
            plat.vm_states.insert(id.clone(), VmLifecycle::Hibernated);
        }
        drop(plat);

        h.teardown("tdshop").await.unwrap();

        let plat = h.plat().await;
        for (id, left) in ours.iter().map(|id| (id, false)).chain([(&other, true)]) {
            let alloc = store.get_vm_allocation(id).unwrap();
            assert_eq!(alloc.is_some(), left, "{id}: allocation");
            let image = images.join(format!("{id}.ext4"));
            assert_eq!(image.exists(), left, "{id}: metadata image");
            let disk = disks.join(format!("{id}.img"));
            assert_eq!(disk.exists(), left, "{id}: data disk");
            assert_eq!(plat.vm_states.contains_key(id), left, "{id}: state");
        }
    }

    /// Absent artifacts count as removed (teardown is retried, so it must be idempotent), but a
    /// removal that fails must be REPORTED: the control plane keeps the id tombstoned until a
    /// retry removes it, so the next owner of the slug can never reopen e.g. `{id}.img`.
    #[tokio::test]
    async fn remove_project_artifacts_is_idempotent_and_reports_failures() {
        let dd = std::env::temp_dir().join(format!("jkb-artifacts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dd);
        let disks = dd.join("data-disks");
        std::fs::create_dir_all(&disks).unwrap();
        std::fs::create_dir_all(dd.join("hosting").join("app").join("live")).unwrap();
        std::fs::write(disks.join("app.holder"), b"x").unwrap();
        // Something `remove_file` can't remove where the data disk image should be.
        std::fs::create_dir_all(disks.join("app.img").join("x")).unwrap();

        let err = remove_project_artifacts(&dd, "app").await.unwrap_err();
        assert!(err.contains("app.img"), "{err}");
        // Every other path was still attempted.
        assert!(!disks.join("app.holder").exists());
        assert!(!dd.join("hosting").join("app").exists());

        std::fs::remove_dir_all(disks.join("app.img")).unwrap();
        remove_project_artifacts(&dd, "app").await.unwrap();
        remove_project_artifacts(&dd, "never-existed")
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dd);
    }
}
