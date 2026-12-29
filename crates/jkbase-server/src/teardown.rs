//! Tearing VMs and projects down: full project teardown, dropping a
//! dedicated DB (and its sibling VM), and the force-stop path every failed lifecycle step falls
//! back to.

use crate::boot::Planes;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::handoff;
use crate::platform::{PlatformState, VmLifecycle, unix_now};
use crate::routes::forget_project;
use crate::tap::{teardown_mail_slot, teardown_tap};
use crate::vm_identity::{VmRole, split_vm_id, vm_id};
use crate::vm_lock::{VmGuard, lock_vm};
use crate::vm_ops::TEARDOWN_WAIT;
use crate::vm_retire::{release_hold, take_handle};
use crate::vm_runtime::reap_firecracker;
use anyhow::Result;
use jkbase_common::vm_paths;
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
            VmRole::Mail => note(
                &mut errors,
                "mail vm",
                crate::mail_vm::teardown(platform, project_id).await,
            ),
        }
    }
    if !errors.is_empty() {
        anyhow::bail!("{}", errors.join("; "));
    }
    info!(project = %project_id, "project torn down");
    Ok(())
}

/// Reap the app or DB VM `vm` is the lock of ([`crate::mail_vm::teardown`] is a mail VM's): stop it,
/// destroy its disk, free its lease, TAP and allocation, drop its rows and artifacts. Returns the
/// steps that failed. `Err`: its Firecracker survived, and nothing past that was touched: the disk
/// must not be destroyed under a live VM, as another project could be handed its loop device.
async fn reap_vm(vm: &VmGuard, platform: &Arc<Mutex<PlatformState>>) -> Result<Vec<String>> {
    let id = vm.id();
    let mut errors: Vec<String> = Vec::new();
    let (handle, data_dir) = {
        let mut plat = platform.lock().await;
        let handle = take_handle(&mut plat, vm);
        (handle, plat.data_dir.clone())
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
    handoff::remove(&vm_paths::run(&data_dir, id), id);
    platform.lock().await.vm_ends.over(id);
    Ok(free_vm(vm, platform, errors).await)
}

/// Free all that the VM `vm` is the lock of had, once it is proven dead: its disk, lease, TAP or slot,
/// rows and artifacts. Adds the steps that failed to `errors`.
pub(crate) async fn free_vm(
    vm: &VmGuard,
    platform: &Mutex<PlatformState>,
    mut errors: Vec<String>,
) -> Vec<String> {
    let id = vm.id();
    let (dd, data_dir) = {
        let mut plat = platform.lock().await;
        lease_from_copy(&mut plat, id);
        (plat.data_disk.clone(), plat.data_dir.clone())
    };
    // The lease goes last, so that nobody can attach a disk that is being destroyed.
    note(&mut errors, "data disk", dd.destroy(id).await);
    release_lease_or_keep(platform, id, &mut errors).await;
    // The TAP goes before the allocation: the VM may take its slot back at once, and mustn't lose its
    // TAP. An app's or database's that won't go keeps the slot from everybody else, until the release
    // deletes it ([`crate::slot_release`]).
    let alloc = platform.lock().await.store.get_vm_allocation(id);
    let slot_free = match (alloc, split_vm_id(id).1) {
        (Ok(None), _) => true,
        (Ok(Some(a)), VmRole::App | VmRole::Db) => {
            note(&mut errors, "tap", teardown_tap(&a.tap_device).await);
            true
        }
        // P0-MBX-1: a fence only ever changes with its slot, and one that won't go keeps the slot.
        (Ok(Some(a)), VmRole::Mail) => match teardown_mail_slot(&a.tap_device).await {
            Ok(()) => true,
            Err(e) => {
                errors.push(format!("slot: {e:#}"));
                false
            }
        },
        // Which TAP and address it has isn't known, so neither is shown free: the retry reads it again.
        (Err(e), _) => {
            errors.push(format!("vm allocation read: {e}"));
            false
        }
    };
    {
        let mut plat = platform.lock().await;
        plat.vm_states.remove(id);
        plat.vm_rootfs_hashes.remove(id);
        plat.fc_stopping.remove(id);
        // A wake-failure backoff must not carry over to the next owner of the id.
        plat.wake_failures.remove(id);
        let r = plat.store.remove_snapshot_meta(id);
        note(&mut errors, "snapshot meta", r);
        if slot_free {
            let r = plat.store.remove_vm_allocation(id);
            note(&mut errors, "vm allocation", r);
        }
    }
    // For a `.db` or `.mail` id the base-only trees (hosting, builds, git, buildcache) don't exist: no-ops.
    let r = remove_project_artifacts(&data_dir, id).await;
    note(&mut errors, "artifacts", r);
    errors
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
    let token = plat.data_disk.copies_of(id).and_then(|c| c.take_lease(id));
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
        let copies = plat.data_disk.copies_of(db_id).cloned();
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
    let Some(db) = lock_vm(platform, &db_id, TEARDOWN_WAIT).await else {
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
    let role = split_vm_id(project_id).1;
    let mut files = vec![vm_paths::metadata_image(data_dir, project_id)];
    // Data disk: legacy `.ext4` plus the loop-managed `.img` + its holder record.
    let disks = vm_paths::data_disks(data_dir, role);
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
    // agent watchdog's reports, which quote the tenant's console output. `disk-restore/{id}/`
    // holds disks that `restore-disk` replaced.
    let per_project = [
        "hosting",
        "builds",
        "buildcache",
        "diagnostics",
        "disk-restore",
    ];
    let mut dirs: Vec<PathBuf> = (per_project.iter())
        .map(|d| data_dir.join(d).join(project_id))
        .collect();
    dirs.push(vm_paths::snapshots(data_dir, project_id));
    dirs.push(vm_paths::run(data_dir, project_id).join(project_id));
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
    match split_vm_id(id).1 {
        VmRole::App | VmRole::Db => {}
        VmRole::Mail => return crate::mail_vm::force_stop(platform, vm, handle).await,
    }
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
    if let Ok(Some(proj)) = plat.store.get_project(id) {
        let _ = plat
            .store
            .set_project_state(&proj, ProjectState::Hibernated);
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
    use jkbase_control::store::test_support::put_raw_vm_allocation;

    /// A deleted project leaves no VM behind, whatever its role: a leftover allocation or disk
    /// would be the next owner's of the id. A project whose id only looks like its VM's is not
    /// touched.
    #[tokio::test]
    async fn teardown_takes_every_vm_of_the_project_and_no_other() {
        let h = Host::new();
        let dir = &h.dir;
        let mut plat = h.plat().await;
        let store = plat.store.clone();
        let owner = Some("t1".into());
        let ours_is = jkbase_control::store::Project {
            tenant_id: owner,
            ..project("tdshop")
        };
        store.create_project(&ours_is).unwrap();
        let ours: Vec<_> = VmRole::ALL.iter().map(|r| vm_id("tdshop", *r)).collect();
        let other = "tdshop-db".to_string();
        let image = |id: &str| vm_paths::metadata_image(dir.path(), id);
        let disk = |id: &str| {
            let disks = vm_paths::data_disks(dir.path(), split_vm_id(id).1);
            disks.join(format!("{id}.img"))
        };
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
            // Only root can free a mail VM's slot: `a_mail_vms_slot_goes_with_its_fence_or_stays`.
            match split_vm_id(id).1 {
                VmRole::App | VmRole::Db => store.save_vm_allocation(&alloc).unwrap(),
                VmRole::Mail => {}
            }
            for f in [image(id), disk(id)] {
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(f, b"x").unwrap();
            }
            plat.vm_states.insert(id.clone(), VmLifecycle::Hibernated);
        }
        // The mail disk goes only as a deleted plane's.
        let mail = jkbase_control::store::test_support::mail_sender;
        mail(&store, "tdshop", "t1", "shop.example", false, 1);
        store.enable_mailboxes("tdshop", "t1", 640, 1).unwrap();
        let plane = store.mailbox_plane("tdshop").unwrap().unwrap();
        store.record_mail_vm(&plane).unwrap();
        std::fs::write(disk("tdshop.mail").with_extension("mbx"), &plane.mbx_id).unwrap();
        store.delete_mailbox_plane("tdshop", 2).unwrap();
        drop(plat);

        h.teardown("tdshop").await.unwrap();

        let plat = h.plat().await;
        for (id, left) in ours.iter().map(|id| (id, false)).chain([(&other, true)]) {
            let alloc = store.get_vm_allocation(id).unwrap();
            assert_eq!(alloc.is_some(), left, "{id}: allocation");
            assert_eq!(image(id).exists(), left, "{id}: metadata image");
            assert_eq!(disk(id).exists(), left, "{id}: data disk");
            assert_eq!(plat.vm_states.contains_key(id), left, "{id}: state");
        }
    }

    /// A slot whose fence can't be shown gone stays taken: its next VM would inherit it. Here the
    /// TAP is no slot's, so it can't be shown, root or not.
    #[tokio::test]
    async fn a_mail_vms_slot_goes_with_its_fence_or_stays() {
        let h = Host::new();
        let store = h.plat().await.store.clone();
        let id = "tdslot.mail";
        let alloc = VmAllocation {
            project_id: id.into(),
            ip: "172.16.0.200".into(),
            tap_device: "jkbtdx".into(),
            mac: String::new(),
            host_id: String::new(),
            placement_epoch: 0,
            held_since: None,
        };
        store.save_vm_allocation(&alloc).unwrap();
        let vm = lock_vm(&h.planes.platform, id, TEARDOWN_WAIT)
            .await
            .unwrap();
        let errors = free_vm(&vm, &h.planes.platform, Vec::new()).await;
        assert!(errors.iter().any(|e| e.starts_with("slot: ")), "{errors:?}");
        assert!(store.get_vm_allocation(id).unwrap().is_some());
    }

    /// Its VM may take the slot back at once, so no TAP is left to delete after the slot goes.
    #[tokio::test]
    async fn a_db_vms_tap_isnt_left_for_after_its_slot() {
        let h = Host::new();
        let id = "tdtap.db";
        let (platform, wait) = (&h.planes.platform, TEARDOWN_WAIT);
        h.plat().await.allocate_vm(id).unwrap();
        let vm = lock_vm(platform, id, wait).await.unwrap();
        let errors = free_vm(&vm, platform, Vec::new()).await;
        assert!(errors.is_empty(), "{errors:?}");
        let plat = h.plat().await;
        assert!(plat.store.get_vm_allocation(id).unwrap().is_none());
        let resting = plat.store.retired_slots(&plat.host_id).unwrap();
        assert_eq!(resting.len(), 1);
    }

    /// Whatever its role, a VM whose slot can't be read keeps it: which TAP to take down first isn't
    /// known.
    #[tokio::test]
    async fn a_slot_that_cant_be_read_stays_with_its_vm() {
        let h = Host::new();
        let platform = &h.planes.platform;
        let store = h.plat().await.store.clone();
        for role in VmRole::ALL {
            let id = &vm_id("tdraw", *role);
            put_raw_vm_allocation(&store, id, b"{");
            let vm = lock_vm(platform, id, TEARDOWN_WAIT).await.unwrap();
            let errors = free_vm(&vm, platform, Vec::new()).await;
            // The one step that failed: giving the slot up wasn't even tried.
            assert_eq!(errors.len(), 1, "{id}: {errors:?}");
            assert!(errors[0].starts_with("vm allocation read: "), "{errors:?}");
            assert!(
                store.get_vm_allocation(id).is_err(),
                "{id}: its row is gone"
            );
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
        // A disk that `restore-disk` replaced.
        let replaced = dd.join("disk-restore").join("app");
        std::fs::create_dir_all(&replaced).unwrap();
        std::fs::write(replaced.join("replaced-1.img"), b"x").unwrap();
        // Something `remove_file` can't remove where the data disk image should be.
        std::fs::create_dir_all(disks.join("app.img").join("x")).unwrap();

        let err = remove_project_artifacts(&dd, "app").await.unwrap_err();
        assert!(err.contains("app.img"), "{err}");
        // Every other path was still attempted.
        assert!(!disks.join("app.holder").exists());
        assert!(!dd.join("hosting").join("app").exists());
        assert!(!replaced.exists());

        std::fs::remove_dir_all(disks.join("app.img")).unwrap();
        remove_project_artifacts(&dd, "app").await.unwrap();
        remove_project_artifacts(&dd, "never-existed")
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dd);
    }
}
