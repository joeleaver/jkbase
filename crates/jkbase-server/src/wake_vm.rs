//! The body of a wake, run under the VM's lock in a task of its own ([`crate::vm_ops::wake`]): restore
//! the VM from its snapshot when that is viable, else cold-boot it, then commit it to Running.

use crate::agent_client::{agent_answers, sync_agent, wait_for_agent};
use crate::boot::Planes;
use crate::data_disk::{DiskBudget, data_disk_mib, fence_data_disk};
use crate::deploy::LAST_SYNC;
use crate::platform::{PlatformState, VmLifecycle};
use crate::project_facts::{
    check_project_has_database, check_project_has_volumes, live_tree, project_is_dedicated,
};
use crate::routes::{drop_routes, register_routes, route_of};
use crate::snapshot_single_use::{deployment_version, snapshots_root, take_restore_plan};
use crate::tap::setup_tap;
use crate::teardown::force_stop_and_cleanup;
use crate::vm_end::{boot_failed, clear_earlier};
use crate::vm_identity::VmRole;
use crate::vm_launch::Launcher;
use crate::vm_lock::VmGuard;
use crate::vm_ops::deploy_locked;
use crate::vm_retire::{clear_leftover, take_handle};
use crate::vm_runtime::write_handoff_record;
use crate::wake::snapshot_restore_decision;
use crate::wake_boot::{Booted, WakeBoot};
use crate::wake_commit::{abort_wake, persist_active, still_this_incarnation};
use crate::{earlier_moves, layer_plan, vm_identity};
use anyhow::{Context, Result};
use jkbase_common::vm_paths;
use jkbase_control::api::DeployCommit;
use jkbase_control::store::VmAllocation;
use jkbase_orch::vm::VmConfig;
use tracing::info;

/// Boot the VM `vm` is the lock of, which its caller saw asleep. The lock is held to the end, by when the
/// VM has its re-adoption record and its routes, or its Firecracker is dead.
///
/// `generation` is the project's incarnation the wake serves: the commit proceeds only if the base
/// project is still this one, so a delete (+ re-register, possibly by another tenant) at ANY point
/// aborts the wake rather than handing the old incarnation's VM to the new row.
pub(crate) async fn boot_vm(
    vm: &VmGuard,
    planes: &Planes,
    generation: Option<String>,
) -> Result<String> {
    let project_id = vm.id();
    if let Some(ip) = already_up(vm, planes, generation.as_deref()).await? {
        return Ok(ip);
    }
    clear_leftover(&planes.platform, vm).await;

    let alloc = {
        let mut plat = planes.platform.lock().await;
        if plat.closing {
            anyhow::bail!("the server is shutting down");
        }
        let alloc = plat.store.get_vm_allocation(project_id)?;
        // Also for the deploy: a shutdown waits for the VMs it sees at work.
        plat.vm_states
            .insert(project_id.to_string(), VmLifecycle::Waking);
        alloc
    };
    let booted = match alloc {
        Some(alloc) => restore_or_boot(vm, planes, alloc, generation).await,
        None => deploy_anew(vm, planes, generation.as_deref()).await,
    };
    let mut plat = planes.platform.lock().await;
    if booted.is_err() {
        no_longer_waking(&mut plat, project_id);
    }
    booted
}

/// A wake has failed, and what it booted is over. (A deploy whose agent is late fails with its VM
/// `Running`: that stays.)
pub(crate) fn no_longer_waking(plat: &mut PlatformState, id: &str) {
    if plat.vm_states.get(id) == Some(&VmLifecycle::Waking) {
        plat.vm_states.remove(id);
        plat.vm_rootfs_hashes.remove(id);
    }
}

/// Boot a VM that has no allocation, from `live`.
async fn deploy_anew(vm: &VmGuard, planes: &Planes, generation: Option<&str>) -> Result<String> {
    let id = vm.id();
    info!(project = %id, "no allocation, cold booting");
    let data_dir = planes.platform.lock().await.data_dir.clone();
    let tree = live_tree(&data_dir, id);
    // Boots the version already served: not an activation, so no commit to observe.
    let booted = deploy_locked(vm, planes, &tree, generation, DeployCommit::unobserved()).await;
    // It may have been one whose own deploy then gave up waiting for the lock, and was undone.
    if live_tree(&data_dir, id) != tree {
        undo_cold_boot(vm, planes).await;
        anyhow::bail!("another version of {id} went live meanwhile");
    }
    if let Err(e) = booted {
        // One that is routed stays: its app is up, and what failed came after it (its database VM).
        let up = planes.platform.lock().await.vms.contains_key(id)
            && route_of(&planes.routing, id).await.is_some();
        if !up {
            undo_cold_boot(vm, planes).await;
        }
        return Err(e);
    }
    let plat = planes.platform.lock().await;
    let alloc = plat.store.get_vm_allocation(id)?;
    Ok(alloc.context("cold boot completed but no allocation")?.ip)
}

/// End what [`deploy_anew`] booted, or began to, if it failed or its version isn't live any more, and
/// give up its slot, so that the next one starts over, in the same slot if it comes soon
/// (`Store::allocate_vm`). Kept with its allocation, the VM would next be booted from the metadata image,
/// which is that version's or may never have been built.
async fn undo_cold_boot(vm: &VmGuard, planes: &Planes) {
    let id = vm.id();
    let (handle, alloc) = {
        let mut plat = planes.platform.lock().await;
        drop_routes(&planes.routing, id).await;
        let alloc = plat.store.get_vm_allocation(id).ok().flatten();
        (take_handle(&mut plat, vm), alloc)
    };
    if let (Some(_), Some(alloc)) = (&handle, &alloc) {
        sync_agent(&alloc.ip, LAST_SYNC).await;
    }
    // It takes the TAP down too. One that won't go keeps the slot from everybody else, until the
    // release deletes it.
    force_stop_and_cleanup(vm, &planes.platform, handle).await;
    if alloc.is_none() {
        return;
    }
    // Once it has rested, the address may go to another project, so nothing may still speak from it.
    let launcher = Launcher::of(&*planes.platform.lock().await);
    let freed = match launcher.reap(id).await {
        Ok(()) => planes.platform.lock().await.store.remove_vm_allocation(id),
        Err(e) => Err(anyhow::anyhow!("firecracker: {e}")),
    };
    if let Err(e) = freed {
        tracing::warn!(project = %id, error = %e, "the slot of a failed cold boot is kept");
    }
}

/// A VM that runs without a route: its deploy gave up waiting for its agent, or a self-fence killed it.
/// Routed if it is the project's committed one and its agent answers by now, ended if not. `Err`: its
/// project is gone, and the teardown that queues for the lock ends it.
async fn already_up(
    vm: &VmGuard,
    planes: &Planes,
    generation: Option<&str>,
) -> Result<Option<String>> {
    let id = vm.id();
    let (committed, alloc) = {
        let plat = planes.platform.lock().await;
        if plat.vm_states.get(id) != Some(&VmLifecycle::Running) || !plat.vms.contains_key(id) {
            return Ok(None);
        }
        let committed = plat.vm_incarnations.current(id).is_some();
        (committed, plat.store.get_vm_allocation(id).ok().flatten())
    };
    if let Some(alloc) = alloc.filter(|_| committed) {
        // As long as the deploy did: a guest that is slow to boot isn't started over.
        if wait_for_agent(&alloc.ip).await.is_ok() && agent_answers(&alloc.ip).await {
            if vm_identity::proxy_routed(vm_identity::split_vm_id(id).1) {
                let (plat, map) = (planes.platform.lock().await, &planes.domains);
                register_routes(&plat, &planes.routing, map, id, generation, &alloc.ip).await?;
                info!(project = %id, ip = %alloc.ip, "VM ran without a route; routed");
            }
            return Ok(Some(alloc.ip));
        }
        sync_agent(&alloc.ip, LAST_SYNC).await;
    }
    tracing::warn!(project = %id, "running, but its agent never answered; booting it anew");
    let handle = take_handle(&mut *planes.platform.lock().await, vm);
    force_stop_and_cleanup(vm, &planes.platform, handle).await;
    Ok(None)
}

async fn restore_or_boot(
    vm: &VmGuard,
    planes: &Planes,
    alloc: VmAllocation,
    wake_generation: Option<String>,
) -> Result<String> {
    let project_id = vm.id();
    let (base_pid, vm_role) = vm_identity::split_vm_id(project_id);
    let platform = &planes.platform;
    let plat = platform.lock().await;

    // The metadata image already exists from deploy (with `_layers.json` baked in);
    // wake reuses it as-is — no rebuild.
    let metadata_image_path = vm_paths::metadata_image(&plat.data_dir, project_id);

    // Per-role/-tier identity: a dedicated DB VM (`{id}.db`) reuses its BASE project's deployment
    // for every store/content read (it has no `hosting/<id>.db/`), so the snapshot version gate
    // (and thus fast-restore) works. A co-located app VM is unchanged (base == project_id).
    let dedicated = project_is_dedicated(&plat.data_dir, base_pid);
    let current_version = deployment_version(&plat.store, &plat.data_dir, project_id);
    let current_rootfs_hash = plat.base_rootfs_hash.clone();
    let cas_dir = plat.data_dir.join("base-rootfs");
    let snapshot_root = snapshots_root(&plat.data_dir, project_id);

    // Whether this VM has a data disk, plus clones of the RWO substrate so the fence (below) can
    // run AFTER dropping the platform lock. The DB VM ALWAYS has one; a dedicated project's app VM
    // must NOT fence a disk on account of the DB (it runs in the sibling VM) — only for its own
    // volumes or a disk it already owns (e.g. a colocated→dedicated migration keeps `{id}.img`).
    let has_disk = match vm_role {
        VmRole::Db | VmRole::Mail => true,
        VmRole::App => {
            check_project_has_volumes(&plat.data_dir, base_pid)
                || (!dedicated && check_project_has_database(&plat.data_dir, base_pid))
                || plat.data_disk.exists(project_id).await.unwrap_or(false)
        }
    };
    let dd = plat.data_disk.clone();
    let disk_budget = DiskBudget::of_wake(&plat, base_pid);
    let ls = plat.lease.clone();
    let hid = plat.host_id.clone();
    let store = plat.store.clone();
    let data_dir = plat.data_dir.clone();

    // The erofs layer attach order for the cold-boot fallback (restore re-derives
    // drives from the snapshot, so this only matters when restore fails/misses). Read
    // the sidecar PAIRED with the metadata image — NOT a recompute from `live`, which
    // can drift from the (last successfully built) image's baked `_layers.json` and
    // mis-assign device letters. Absent ⇒ legacy/static image with no layers.
    let layer_paths = layer_plan::read_layer_paths(&metadata_image_path);

    // Size by ROLE: an app VM wakes at App sizing (unchanged), a dedicated DB VM (`{id}.db`) at
    // the lean DB sizing. A restore reads the size back from `SnapshotMeta`, which was stamped at
    // hibernate from this SAME `vm_size_for`, so the snapshot and restore sizes can't drift.
    let vm_size = vm_identity::vm_size_for(vm_role);
    let mut config = VmConfig {
        firecracker_bin: plat.firecracker_bin.clone(),
        kernel_path: plat.kernel_path.clone(),
        rootfs_path: plat.base_rootfs_path.clone(),
        metadata_image_path: Some(metadata_image_path),
        layer_paths,
        data_disk_path: None,
        vcpu_count: vm_size.vcpu_count,
        mem_size_mib: vm_size.mem_size_mib,
        tap_device: Some(alloc.tap_device.clone()),
        guest_mac: Some(alloc.mac.clone()),
        guest_ip: Some(alloc.ip.clone()),
        gateway_ip: Some("172.16.0.1".to_string()),
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let runtime_dir = vm_paths::run(&plat.data_dir, project_id);
    let launcher = Launcher::of(&plat);
    let mail_disk_mib = match vm_role {
        VmRole::App | VmRole::Db => None,
        VmRole::Mail => {
            anyhow::ensure!(
                current_version.is_some(),
                "{project_id} has no image to boot"
            );
            Some(crate::mail_vm::disk_mib(
                &plat.store,
                &plat.data_dir,
                base_pid,
            )?)
        }
    };
    drop(plat);

    clear_earlier(platform, &launcher, vm).await?;
    // A look only: the record is consumed, and decided on, once the disk is there.
    let kind = {
        let found = store.get_snapshot_meta(project_id).ok().flatten();
        let (restore, _) = snapshot_restore_decision(found.as_ref(), current_version, &cas_dir);
        restore.map_or(launcher.starts_as(vm_role), |r| r.kind)
    };
    setup_tap(&alloc.tap_device, vm_role, kind).await?;

    // Fence the data disk read-write-once BEFORE restore/boot, so the restored guest
    // — which would otherwise re-derive the RW data drive straight from the snapshot,
    // bypassing the gate — only ever writes through the exclusivity attach. The
    // restore path patches the data drive to this fenced device; refuse→cold-boot
    // (reap + retry, else error) lives in fence_data_disk. None when no data disk.
    let disk_guard = if has_disk {
        // Sized from the BASE project's `_database.json` and `_volumes.json` — the DB VM has no
        // `hosting/<id>.db/` — within the project-wide budget; fenced under the RENDERED id.
        let holds_db = match vm_role {
            VmRole::App => !dedicated,
            VmRole::Db => true,
            VmRole::Mail => false,
        };
        let disk_mib = match mail_disk_mib {
            Some(mib) => mib,
            None => data_disk_mib(&data_dir, project_id, holds_db, &disk_budget).await,
        };
        let g = fence_data_disk(&dd, &ls, &hid, project_id, disk_mib, &launcher).await?;
        config.data_disk_path = Some(g.device());
        Some(g)
    } else {
        None
    };
    // A grown disk can't be restored onto: the snapshot's guest believes the old size and would
    // never grow its fs, so it cold-boots (the agent grows at mount).
    let disk_grown = disk_guard.as_ref().is_some_and(|g| g.grown);

    // CONSUME the snapshot record — the last step before anything boots over the data disk,
    // restore and cold boot alike (see [`crate::snapshot_single_use`]). From here on no record
    // exists, so no later exit of this wake — an abort, a panic, a crash of the server or the host —
    // can leave a snapshot that a later wake would resume onto the disk this guest is about to
    // write. Consuming it this late (after the TAP and fence, which can fail before any guest
    // runs) keeps it for the retry on those.
    //
    // The decision is made on what was consumed. A restore is byte-correct ONLY if the snapshot
    // stamps the rootfs it ACTUALLY ran (valid hex, its immutable CAS blob still present) AND its
    // deployment version still matches the project's current version (so the metadata image +
    // erofs layers it bakes by fixed path are the current, coherent set). Anything else fails
    // OPEN to a clean cold boot from the current rootfs — never a brick. The reason becomes the
    // `wake_outcome` so a post-deploy spike in cold-boot fallbacks (e.g. a bad staged rootfs) is
    // visible instead of silent. A store failure consumes nothing, so nothing may boot: the wake
    // fails like any other before the guest runs.
    let plan = take_restore_plan(
        &platform.lock().await.store,
        project_id,
        &snapshot_root,
        current_version,
        &cas_dir,
        disk_grown,
    );
    let plan = match plan {
        Ok(p) => p,
        Err(e) => {
            if let Some(g) = disk_guard {
                g.release().await;
            }
            return Err(e.context(format!("consume snapshot record of {project_id}")));
        }
    };

    // Restored or cold, and its agent ready. What failed is over before its disk is let go, AWAITED (not
    // via the Drop backstop), so that a re-wake or redeploy can't race the cleanup and fail transiently
    // with LeaseHeld/RwoUnsafe.
    let mut boot = WakeBoot {
        id: project_id,
        slot: &alloc,
        config: &config,
        rootfs_hash: &current_rootfs_hash,
        cas_dir: &cas_dir,
        launcher: &launcher,
        store: &store,
        tap_for: Some(kind),
    };
    let booted = boot.run(&plan).await;
    // Only the restored VM knows the connections its sleep left open. (Nobody waits for this one by
    // address: it has no route yet.)
    if !booted.as_ref().is_ok_and(Booted::is_restored) {
        platform.lock().await.vm_ends.over(project_id);
    }
    let Booted {
        vm: fc,
        rootfs_hash: ran_hash,
        outcome,
        of_earlier,
    } = match booted {
        Ok(booted) => booted,
        Err(e) => {
            boot_failed(platform, &launcher, project_id, None, disk_guard).await;
            return Err(e);
        }
    };

    let mut plat = platform.lock().await;

    // Re-validate the project is still the incarnation this wake started for before committing
    // the VM. A delete tears down under the VM's lock, but its row goes before that: don't boot a
    // ghost, and a re-register of the slug must not inherit this wake's VM (see [`abort_wake`]).
    //
    // Look up the BASE project: a dedicated DB VM (`{id}.db`) has no project row of its own, so
    // checking the rendered id aborted EVERY DB-VM wake as "deleted" — a hibernated DB VM could
    // never come back short of a redeploy, and each attempt was a full unthrottled FC boot.
    if !still_this_incarnation(&plat.store, base_pid, wake_generation.as_deref()) {
        abort_wake(plat, project_id, fc, disk_guard, &runtime_dir).await;
        anyhow::bail!("project {project_id} was deleted or replaced during wake; aborting");
    }

    // Record Firecracker's PID as the data-disk writer (FATAL — see the deploy commit) and
    // capture the fence facts for the handoff. The guard stays ARMED until the VM is committed
    // below, so every abort before then releases the disk awaited.
    let fc_pid = fc.pid();
    let mut writer_pid_err = None;
    let (loop_dev, lease_epoch) = if let Some(guard) = &disk_guard {
        if let Some(pid) = fc_pid {
            let dd2 = plat.data_disk.clone();
            if let Err(e) = dd2.set_writer_pid(project_id, guard.token(), pid).await {
                writer_pid_err = Some(e);
            }
        }
        let dev = guard.loop_dev().to_string_lossy().into_owned();
        (Some(dev), Some(guard.token().epoch))
    } else {
        (None, None)
    };
    if let Some(e) = writer_pid_err {
        abort_wake(plat, project_id, fc, disk_guard, &runtime_dir).await;
        return Err(anyhow::anyhow!("commit set_writer_pid {project_id}: {e}"));
    }

    // Persist Active BEFORE committing the VM, as a CAS on the generation captured when the wake
    // started (see [`persist_active`]). A refusal means the project was deleted or re-registered
    // during the wake, so the VM must not run; a store failure aborts too, rather than leaving a
    // VM marked Running whose wake reported an error.
    if let Err(e) = persist_active(&plat.store, project_id, wake_generation.clone()) {
        abort_wake(plat, project_id, fc, disk_guard, &runtime_dir).await;
        if jkbase_control::store::is_project_write_conflict(&e) {
            anyhow::bail!("{e} during wake; aborting");
        }
        return Err(e.context(format!("persist Active for {project_id}")));
    }

    // Commit: DISARM the guard and hold the token for the VM's lifetime (released on
    // hibernate/stop/teardown).
    if let Some(guard) = disk_guard {
        plat.disk_tokens
            .insert(project_id.to_string(), guard.disarm());
    }
    if of_earlier {
        earlier_moves::restored(&plat, project_id);
    }
    plat.vms.insert(project_id.to_string(), fc);
    plat.vm_states
        .insert(project_id.to_string(), VmLifecycle::Running);
    plat.vm_incarnations.commit(project_id);
    // Track the rootfs this VM actually ran so the NEXT hibernate stamps the truthful hash
    // (a restored VM ran the OLD blob, not `current`). Clear any prior wake-failure throttle.
    plat.vm_rootfs_hashes
        .insert(project_id.to_string(), ran_hash.clone());
    plat.wake_failures.remove(project_id);
    // App VMs register their fast-path route + domains in the same critical section, so that no visitor
    // finds this one `Running` without a route. One the proxy may not route to must NOT enter the
    // table; its address is the allocation IP, returned below.
    let routed = if vm_identity::proxy_routed(vm_role) {
        let (generation, map) = (wake_generation.as_deref(), &planes.domains);
        register_routes(
            &plat,
            &planes.routing,
            map,
            project_id,
            generation,
            &alloc.ip,
        )
        .await
    } else {
        Ok(())
    };
    drop(plat);

    // Persist the re-adoption record (mirrors the deploy commit; removed on every teardown).
    write_handoff_record(
        &runtime_dir,
        project_id,
        fc_pid,
        &alloc,
        loop_dev,
        lease_epoch,
        ran_hash,
        current_version,
    );

    // Refused: the next request routes it, or its teardown, queued for the lock, ends it.
    routed?;
    info!(project = %project_id, ip = %alloc.ip, wake_outcome = outcome, "VM awake");
    Ok(alloc.ip)
}

#[cfg(test)]
#[path = "wake_vm_tests.rs"]
mod tests;
