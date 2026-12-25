//! A wake: the single-flight election, and the driver it elects, which restores the VM from its
//! snapshot when that is viable, else cold-boots it, then commits it to Running. The driver is a task
//! of its own, so it reaches its end, up or cleaned up, though the request that started it is gone.

use crate::agent_client::{resync_clock_agent, wait_for_agent};
use crate::data_disk::{DiskBudget, data_disk_mib, fence_data_disk};
use crate::db_vm::wait_for_db_vm_running;
use crate::deploy::deploy_for_wake;
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, RUNTIME_CGROUP_PARENT, VmLifecycle, settle_failed_deploy};
use crate::project_facts::{
    check_project_has_database, check_project_has_volumes, project_is_dedicated,
};
use crate::sleeps::GRACE;
use crate::snapshot_single_use::{deployment_version, snapshots_root, take_restore_plan};
use crate::tap::setup_tap;
use crate::vm_identity::VmRole;
use crate::vm_launch::Launcher;
use crate::vm_repair::{route_or_stop, undo_cold_boot};
use crate::vm_routes::register_routes;
use crate::vm_runtime::write_handoff_record;
use crate::wake::{WAKE_BACKOFF, WakingGuard, wait_for_route};
use crate::wake_commit::{abort_wake, persist_active, still_this_incarnation};
use crate::{layer_plan, vm_identity};
use anyhow::{Context, Result};
use jkbase_common::routing::vm_key;
use jkbase_common::vm_paths;
use jkbase_control::store::Store;
use jkbase_orch::vm::{VmConfig, VmInstance};
use jkbase_proxy::DomainMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// How long a request waits for a VM that is falling asleep to be up again or asleep. Either takes
/// seconds; what may take minutes is called off, or given up after [`GRACE`].
const SETTLE_WAIT: Duration = Duration::from_secs(30);
const _: () = assert!(GRACE.as_secs() * 2 <= SETTLE_WAIT.as_secs());

pub(crate) async fn wake_project_inner(
    project_id: &str,
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    domain_map: DomainMap,
    shipper: Arc<LogShipper>,
) -> Result<String> {
    let (base_pid, vm_role) = vm_identity::split_vm_id(project_id);
    let mut plat = platform.lock().await;

    // Throttle a project that just failed to wake: fast-fail (the proxy retries) within
    // WAKE_BACKOFF, so continuous traffic at a broken/doomed project can't spin unbounded full
    // boot attempts — each of which bumps the data-disk lease epoch and spawns Firecracker(s).
    if let Some(t) = plat.wake_failures.get(project_id)
        && t.elapsed() < WAKE_BACKOFF
    {
        drop(plat);
        anyhow::bail!("project {project_id} recently failed to wake; retry shortly");
    }

    match vm_role {
        VmRole::App | VmRole::Db => {}
        VmRole::Mail => crate::mail_vm::may_run(&plat.store, &plat.data_dir, base_pid)?,
    }

    match plat.vm_states.get(project_id) {
        Some(VmLifecycle::Waking) => {
            drop(plat);
            // With no route to wait for, a concurrent waiter waits on the VM's lifecycle and
            // resolves its IP from the allocation. An app VM waits for its route.
            if !vm_identity::proxy_routed(vm_role) {
                return wait_for_db_vm_running(project_id, &platform).await;
            }
            return wait_for_route(project_id, &platform, &routing).await;
        }
        Some(VmLifecycle::Running) => {
            if !vm_identity::proxy_routed(vm_role) {
                // Not in the routing table by design; the allocation is the VM's stable address.
                if let Ok(Some(a)) = plat.store.get_vm_allocation(project_id) {
                    return Ok(a.ip);
                }
                anyhow::bail!("VM {project_id} running but has no allocation");
            }
            let table = routing.read().await;
            if let Some(ip) = table.get(&vm_key(project_id)) {
                return Ok(ip.clone());
            }
            // Without a route: its deploy is still at work, or it is ours to put right (below).
        }
        Some(VmLifecycle::Hibernating) => {
            // Keep it awake, or wait until it sleeps if it is past that; then look again.
            plat.sleeps.call_off(project_id);
            drop(plat);
            let asked = tokio::time::Instant::now();
            while asked.elapsed() < SETTLE_WAIT {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let p = platform.lock().await;
                if p.vm_states.get(project_id) != Some(&VmLifecycle::Hibernating) {
                    drop(p);
                    return Box::pin(wake_project_inner(
                        project_id,
                        platform.clone(),
                        routing,
                        domain_map,
                        shipper,
                    ))
                    .await;
                }
            }
            anyhow::bail!("timed out waiting for {project_id}, which was falling asleep");
        }
        // No lifecycle state — cold boot
        Some(VmLifecycle::Hibernated) | None => {}
    }
    // A deploy is bringing the VM up and will route it. A boot beside it would be a second
    // Firecracker on the same TAP and disk, and a repair would restart a VM that is still starting.
    if vm_identity::proxy_routed(vm_role) && plat.deploying.contains(base_pid) {
        drop(plat);
        return wait_for_route(project_id, &platform, &routing).await;
    }

    // We are the elected wake driver. Nothing awaits between `Waking` and the spawn, so from here on
    // it is the driver that ends it, whatever becomes of this request.
    let running = plat
        .vm_states
        .insert(project_id.to_string(), VmLifecycle::Waking)
        == Some(VmLifecycle::Running);
    let guard = WakingGuard::new(platform.clone(), project_id.to_string());
    drop(plat);
    let id = project_id.to_string();
    let driver = async move {
        let woken = drive(&id, running, &platform, routing, domain_map, shipper).await;
        match &woken {
            Ok(_) => guard.commit(),
            Err(e) => {
                // Said here too: the request that would report it may be gone.
                warn!(project = %id, error = format!("{e:#}"), "wake failed");
                guard.failed().await;
            }
        }
        woken
    };
    tokio::spawn(driver).await.context("wake task")?
}

/// The elected driver's work, with `Waking` set. `running`: the VM ran, but without a route.
async fn drive(
    project_id: &str,
    running: bool,
    platform: &Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    domain_map: DomainMap,
    shipper: Arc<LogShipper>,
) -> Result<String> {
    if running && let Some(ip) = route_or_stop(project_id, platform, &routing, &domain_map).await? {
        return Ok(ip);
    }
    let (base_pid, vm_role) = vm_identity::split_vm_id(project_id);
    let plat = platform.lock().await;

    let alloc = match plat.store.get_vm_allocation(project_id)? {
        Some(a) => a,
        None => {
            // No allocation — need a full cold boot, as a deploy does it. It boots from the id's own
            // deployment tree, which only an app VM has: for a DB VM it fails, and the project's
            // next deploy boots it.
            anyhow::ensure!(
                vm_identity::booted_by_deploy(vm_role),
                "{project_id} has no allocation, and no deploy boots it"
            );
            // Deleted before this wake began; a delete from here on waits for its end.
            anyhow::ensure!(
                plat.store.get_project(base_pid)?.is_some(),
                "project {project_id} is deleted"
            );
            // Marked until what a failure leaves is cleaned up too, not just while the deploy runs.
            let _deploying = plat.deploying.begin(project_id);
            drop(plat);
            return cold_boot_afresh(project_id, platform, routing, domain_map, shipper).await;
        }
    };

    // The metadata image already exists from deploy (with `_layers.json` baked in);
    // wake reuses it as-is — no rebuild.
    let metadata_image_path = vm_paths::metadata_image(&plat.data_dir, project_id);

    // Per-role/-tier identity: a dedicated DB VM (`{id}.db`) reuses its BASE project's deployment
    // for every store/content read (it has no `hosting/<id>.db/`), so the snapshot version gate
    // (and thus fast-restore) works. A co-located app VM is unchanged (base == project_id).
    let dedicated = project_is_dedicated(&plat.data_dir, base_pid);
    let current_version = deployment_version(&plat.store, &plat.data_dir, project_id);
    // The incarnation this wake serves: the commit below proceeds only if the base project is
    // still this one, so a delete (+ re-register, possibly by another tenant) at ANY point during
    // the wake aborts it rather than handing the old incarnation's VM to the new row.
    let wake_generation = plat.store.project_generation(base_pid)?;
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
    let disk_budget = DiskBudget::of(&plat, base_pid);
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
        runtime_cgroup_parent: Some(PathBuf::from(RUNTIME_CGROUP_PARENT)),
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

    match vm_role {
        VmRole::App | VmRole::Db => {}
        VmRole::Mail => crate::mail_vm::clear_earlier(platform, &launcher, project_id).await?,
    }
    setup_tap(&alloc.tap_device, vm_role).await?;

    // Fence the data disk read-write-once BEFORE restore/boot, so the restored guest
    // — which would otherwise re-derive the RW data drive straight from the snapshot,
    // bypassing the gate — only ever writes through the exclusivity attach. The
    // restore path patches the data drive to this fenced device; refuse→cold-boot
    // (reap + retry, else error) lives in fence_data_disk. None when no data disk.
    let disk_guard = if has_disk {
        // Sized from the BASE project's `_database.json` ([database].size) — the DB VM has no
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
        let mut g = fence_data_disk(&dd, &ls, &hid, project_id, disk_mib).await?;
        match vm_role {
            VmRole::App | VmRole::Db => {}
            VmRole::Mail => g.reap_first(launcher.clone()),
        }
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

    // Boot (restore-or-cold) + agent readiness, fenced by `disk_guard`. Returns the VM, the
    // rootfs hash it ACTUALLY ran (stamped into the next snapshot), and a `wake_outcome` for
    // observability. On Err we release the fenced disk + lease AWAITED (not via the Drop
    // backstop) so a re-wake/re-deploy can't race a fire-and-forget cleanup and fail transiently
    // with LeaseHeld/RwoUnsafe.
    let boot: Result<(VmInstance, String, &'static str)> = async {
        // Cold boot the CURRENT rootfs; shared by the non-viable path and the restore fallbacks.
        // Reuses the already-held `disk_guard` (config.data_disk_path) — never re-fences — so a
        // restore fallback can't self-deadlock against its own just-released lease.
        async fn cold_boot(
            project_id: &str,
            config: &VmConfig,
            launcher: &Launcher,
            store: &Store,
            agent_ip: &str,
            current_hash: &str,
            outcome: &'static str,
        ) -> Result<(VmInstance, String, &'static str)> {
            match vm_identity::split_vm_id(project_id) {
                (_, VmRole::App | VmRole::Db) => {}
                (base, VmRole::Mail) => store.mail_vm_starts_cold(base)?,
            }
            let mut vm = launcher.start(project_id, config).await?;
            // Synchronous-to-death on agent-wait failure, mirroring the restore arm's
            // `restored.stop().await`: a bare `?` here would drop `vm` (SIGKILL via Drop, NOT
            // awaited), so the caller's `disk_guard.release()` could `losetup -d` the data disk
            // out from under a still-dying FC. `stop()` reaps the FC before we return Err.
            if let Err(e) = wait_for_agent(agent_ip).await {
                let _ = vm.stop().await;
                return Err(e);
            }
            Ok((vm, current_hash.to_string(), outcome))
        }

        let (vm, ran_hash, outcome) = if let (Some(consumed), Some(hash)) =
            (plan.consumed.as_ref(), plan.restore_hash.as_ref())
        {
            let snap_path = PathBuf::from(&consumed.meta().snapshot_path);
            let mem_path = PathBuf::from(&consumed.meta().mem_file_path);
            info!(project = %project_id, "restoring from snapshot");
            let restored = launcher
                .restore(project_id, &config, &snap_path, &mem_path)
                .await;
            // Loaded (Firecracker maps the mem file; unlinking it under the mapping is safe) or
            // failed: either way the consumed files are inert now.
            consumed.remove_files().await;
            match restored {
                Ok(mut restored) => match wait_for_agent(&alloc.ip).await {
                    Ok(()) => (restored, hash.clone(), "restored"),
                    Err(e) => {
                        // Restore resumed the guest but its agent never came ready (corrupt/wedged
                        // snapshot, or a tenant pinned hostile RAM before hibernate). Synchronously
                        // REAP the restored FC (stop = SIGKILL + waitpid, so it releases the fenced
                        // data loop BEFORE the cold boot reopens it — never two Firecrackers on one
                        // RWO disk), then cold-boot the current rootfs reusing the held fence. The
                        // snapshot was consumed before the restore, so later wakes cold-boot
                        // directly rather than repeating this ~10s+ cycle.
                        tracing::warn!(project = %project_id, error = %e, "restored VM agent not ready; reaping + cold booting");
                        // The whole no-double-writer guarantee rests on FC1 being dead before the
                        // cold boot reopens the fenced loop: if that isn't confirmed, fail the wake.
                        restored.stop().await.context("reap the restored VM before a cold boot")?;
                        cold_boot(
                            project_id,
                            &config,
                            &launcher,
                            &store,
                            &alloc.ip,
                            &current_rootfs_hash,
                            "restore_ok_agent_fail_coldboot",
                        )
                        .await?
                    }
                },
                Err(e) => {
                    tracing::warn!(project = %project_id, error = %e, "snapshot restore failed, cold booting");
                    // `restore_from_snapshot` reaped its Firecracker (SIGKILL + waitpid) before
                    // returning Err, even if it had resumed the guest, so the cold boot can't
                    // overlap it on the fenced disk. Clean up its socket by EXACT path — never a
                    // `pkill -f firecracker.*{id}` substring (which could reap a project whose id
                    // contains this one).
                    let failed_sock = runtime_dir.join(project_id).join("firecracker.sock");
                    if failed_sock.exists() {
                        let _ = tokio::fs::remove_file(&failed_sock).await;
                    }
                    cold_boot(
                        project_id,
                        &config,
                        &launcher,
                        &store,
                        &alloc.ip,
                        &current_rootfs_hash,
                        "restore_failed_coldboot",
                    )
                    .await?
                }
            }
        } else {
            info!(project = %project_id, reason = plan.outcome, "cold booting (no viable snapshot)");
            if let Some(consumed) = &plan.consumed {
                consumed.remove_files().await;
            }
            cold_boot(
                project_id,
                &config,
                &launcher,
                &store,
                &alloc.ip,
                &current_rootfs_hash,
                plan.outcome,
            )
            .await?
        };

        // A restored snapshot resumes with its wall clock frozen at snapshot time, so
        // it lags by the whole hibernation; a cold boot's tsc clock is undisciplined.
        // Nudge the agent to re-read its KVM PTP reference and step CLOCK_REALTIME now,
        // so the first request after wake sees correct time instead of waiting for the
        // agent's periodic discipline tick. Best-effort — never fail a wake on this.
        resync_clock_agent(&alloc.ip).await;
        Ok((vm, ran_hash, outcome))
    }
    .await;
    let (vm, ran_hash, outcome) = match boot {
        Ok(t) => t,
        Err(e) => {
            // Release the fenced disk AWAITED, before the caller ends `Waking`: the disk is fully
            // released before the next request can re-fence, so the retry doesn't hit a transient
            // LeaseHeld/RwoUnsafe.
            if let Some(g) = disk_guard {
                let over = match vm_role {
                    VmRole::App | VmRole::Db => true, // each arm above saw to it
                    VmRole::Mail => {
                        let over = crate::mail_vm::prove_over(platform, &launcher, project_id);
                        over.await.is_ok()
                    }
                };
                if over {
                    g.release().await;
                } else {
                    let mut p = platform.lock().await;
                    p.disk_tokens.insert(project_id.to_string(), g.hold());
                }
            }
            return Err(e);
        }
    };

    let mut plat = platform.lock().await;

    // Re-validate the project is still the incarnation this wake started for before committing
    // the VM. handle_teardown waits out our `Waking` state, so a delete can't race the body above
    // — but a delete that landed BEFORE we set Waking would leave us booting a ghost, and a
    // re-register of the slug must not inherit this wake's VM. If so, abort (see [`abort_wake`]).
    //
    // Look up the BASE project: a dedicated DB VM (`{id}.db`) has no project row of its own, so
    // checking the rendered id aborted EVERY DB-VM wake as "deleted" — a hibernated DB VM could
    // never come back short of a redeploy, and each attempt was a full unthrottled FC boot.
    if !still_this_incarnation(&plat.store, base_pid, wake_generation.as_deref()) {
        abort_wake(plat, project_id, vm, disk_guard, &runtime_dir).await;
        anyhow::bail!("project {project_id} was deleted or replaced during wake; aborting");
    }

    // Record Firecracker's PID as the data-disk writer (FATAL — see the deploy commit) and
    // capture the fence facts for the handoff. The guard stays ARMED until the VM is committed
    // below, so every abort before then releases the disk awaited.
    let fc_pid = vm.pid();
    let mut writer_pid_err = None;
    let (loop_dev, lease_epoch) = if let Some(guard) = &disk_guard {
        if let Some(pid) = fc_pid {
            let dd2 = plat.data_disk.clone();
            if let Err(e) = dd2.set_writer_pid(project_id, guard.token(), pid).await {
                writer_pid_err = Some(e);
            }
        }
        let dev = guard.device().to_string_lossy().into_owned();
        (Some(dev), Some(guard.token().epoch))
    } else {
        (None, None)
    };
    if let Some(e) = writer_pid_err {
        abort_wake(plat, project_id, vm, disk_guard, &runtime_dir).await;
        return Err(anyhow::anyhow!("commit set_writer_pid {project_id}: {e}"));
    }

    // Persist Active BEFORE committing the VM, as a CAS on the generation captured when the wake
    // started (see [`persist_active`]). A refusal means the project was deleted or re-registered
    // during the wake, so the VM must not run; a store failure aborts too, rather than leaving a
    // VM marked Running whose wake reported an error.
    if let Err(e) = persist_active(&plat.store, project_id, wake_generation) {
        abort_wake(plat, project_id, vm, disk_guard, &runtime_dir).await;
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
    plat.vms.insert(project_id.to_string(), vm);
    plat.vm_states
        .insert(project_id.to_string(), VmLifecycle::Running);
    plat.vm_incarnations.commit(project_id);
    // Track the rootfs this VM actually ran so the NEXT hibernate stamps the truthful hash
    // (a restored VM ran the OLD blob, not `current`). Clear any prior wake-failure throttle.
    plat.vm_rootfs_hashes
        .insert(project_id.to_string(), ran_hash.clone());
    plat.wake_failures.remove(project_id);
    // App VMs register their fast-path route + domains, in the same critical section, so that a
    // Running one without a route is never just a wake about to add it. One the proxy may not route
    // to must NOT enter the table; its address is the allocation IP, returned below.
    let routed = if vm_identity::proxy_routed(vm_role) {
        register_routes(&plat, &routing, &domain_map, project_id, &alloc.ip).await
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

    routed?;
    info!(project = %project_id, ip = %alloc.ip, wake_outcome = outcome, "VM awake");
    Ok(alloc.ip)
}

/// Boot an app VM that has no allocation, through the deploy path, and return its address.
async fn cold_boot_afresh(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    domain_map: DomainMap,
    shipper: Arc<LogShipper>,
) -> Result<String> {
    info!(project = %project_id, "no allocation, cold booting");
    let booted = deploy_for_wake(
        project_id,
        platform.clone(),
        routing.clone(),
        domain_map,
        shipper,
    )
    .await;
    if let Err(e) = booted {
        let db_id = vm_identity::vm_id(project_id, vm_identity::VmRole::Db);
        settle_failed_deploy(platform, &routing, &db_id).await;
        undo_cold_boot(project_id, platform, &routing).await;
        return Err(e);
    }
    let alloc = platform.lock().await.store.get_vm_allocation(project_id)?;
    alloc
        .map(|a| a.ip)
        .with_context(|| format!("{project_id} lost its allocation after its cold boot"))
}

#[cfg(test)]
#[path = "wake_vm_tests.rs"]
mod tests;
