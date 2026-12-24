//! The dedicated managed-DB VM (`{project_id}.db`, P2): booting or replacing it on deploy, and
//! waiting for it to come up.

use crate::agent_client::wait_for_agent;
use crate::data_disk::{DiskBudget, data_disk_mib, fence_data_disk};
use crate::platform::{PlatformState, RUNTIME_CGROUP_PARENT, VmLifecycle};
use crate::tap::setup_tap;
use crate::vm_ops::{DEPLOY_WAIT, vm_locks};
use crate::vm_retire::{release_hold, settled, take_handle};
use crate::vm_runtime::write_handoff_record;
use crate::{layer_plan, vm_identity};
use anyhow::{Context, Result};
use jkbase_orch::vm::{VmConfig, VmInstance};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::info;

/// Boot (or, on redeploy, replace) a project's dedicated DB VM (`{project_id}.db`). Mirrors the
/// app-VM cold boot but for a lean, rhypedb-only sibling: its OWN IP/TAP + data disk
/// (`{id}.db.img`) + metadata image (`content-images/{id}.db.ext4`, built `DbOnly`), booted at
/// [`vm_identity::DB_VM_SIZE`] and committed into the platform maps under the rendered id. All
/// deployment/store reads use the BASE `project_id` (the DB VM has no `hosting/<id>.db/` — it
/// reuses the app's live tree); all per-VM-instance state uses the rendered `db_id`. A boot error
/// propagates so the caller fails the deploy (retryable) rather than half-provisioning.
///
/// Takes the DB VM's lock itself; a deploy calls this holding the app's (see [`crate::vm_lock`]).
pub(crate) async fn boot_db_vm(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
    db_reach: Option<&jkbase_common::config::DbReachFacts>,
) -> Result<()> {
    let db_id = vm_identity::vm_id(project_id, vm_identity::VmRole::Db);

    // Held to the end, so that a drop or delete can't free the allocation, TAP or disk under it.
    let locks = vm_locks(platform).await;
    let busy = || anyhow::anyhow!("DB VM {db_id} busy for ~80s; retry deploy");
    let db_guard = locks.lock(&db_id, DEPLOY_WAIT).await.ok_or_else(busy)?;

    // Supersede a prior DB VM (redeploy), as the app's deploy does: its stale snapshot, the VM, its
    // hold on the disk.
    let old = {
        let plat = settled(platform, &db_guard, DEPLOY_WAIT).await;
        let mut plat = plat.ok_or_else(busy)?;
        let snapshot_dir = plat.data_dir.join("snapshots").join(&db_id);
        let _ = std::fs::remove_dir_all(&snapshot_dir);
        let _ = plat.store.remove_snapshot_meta(&db_id);
        take_handle(&mut plat, &db_guard)
    };
    if let Some(mut old) = old {
        let _ = old.stop().await;
    }
    release_hold(platform, &db_guard).await;

    // What the slow build + fence + boot need, read under one short platform lock.
    let (
        disk_budget,
        data_dir,
        dd,
        ls,
        hid,
        firecracker_bin,
        kernel_path,
        rootfs_path,
        platform_egress,
        alloc,
    ) = {
        let plat = platform.lock().await;
        // Allocate (or reuse) the DB VM's own IP under the `{id}.db` allocation row — a 2nd octet.
        let (alloc, created) = plat.allocate_vm(&db_id)?;
        if created {
            info!(project = %project_id, db_vm = %db_id, ip = %alloc.ip, "allocated DB VM IP");
        }
        let disk_budget = DiskBudget::of(&plat, project_id);
        (
            disk_budget,
            plat.data_dir.clone(),
            plat.data_disk.clone(),
            plat.lease.clone(),
            plat.host_id.clone(),
            plat.firecracker_bin.clone(),
            plat.kernel_path.clone(),
            plat.base_rootfs_path.clone(),
            plat.platform_egress.clone(),
            alloc,
        )
    };

    let content_dir = data_dir.join("hosting").join(project_id).join("live");
    let runtime_dir = data_dir.join("run");
    setup_tap(&alloc.tap_device).await?;

    // Build the DB VM's OWN metadata image (DbOnly: rhypedb overlay + `_database.json`/`_database/`
    // only — no app servers/routes/sites) + resolve its layer blobs from the same live tree.
    let metadata_image_path = data_dir
        .join("content-images")
        .join(format!("{db_id}.ext4"));
    let plan = {
        let content_dir = content_dir.clone();
        let store_dir = data_dir.join("baselayers");
        let out = metadata_image_path.clone();
        let db_reach = db_reach.cloned();
        tokio::task::spawn_blocking(move || -> anyhow::Result<layer_plan::LayerPlan> {
            let plan = layer_plan::compute_layer_plan_with(
                &content_dir,
                &store_dir,
                true,
                true,
                layer_plan::ImageContent::DbOnly,
            )?;
            layer_plan::build_metadata_image_with(
                &content_dir,
                &plan,
                &std::collections::BTreeMap::new(),
                &platform_egress,
                None,
                db_reach.as_ref(),
                None, // the DB VM carries no L4 ports (L4 is app-VM only)
                &out,
                layer_plan::ImageContent::DbOnly,
            )?;
            Ok(plan)
        })
        .await
        .context("DB VM metadata image build task")??
    };

    // Fence the DB VM's OWN data disk (`{id}.db.img`), sized from the BASE project's
    // `_database.json` (`[database].size`) within the project-wide storage budget. The `.db`
    // scope is validator-legal (F1).
    let disk_mib = data_disk_mib(&data_dir, &db_id, true, &disk_budget).await;
    let disk_guard = fence_data_disk(&dd, &ls, &hid, &db_id, disk_mib).await?;

    let db_size = vm_identity::vm_size_for(vm_identity::VmRole::Db);
    let config = VmConfig {
        firecracker_bin,
        kernel_path,
        rootfs_path,
        metadata_image_path: Some(metadata_image_path),
        layer_paths: plan.layer_paths.clone(),
        data_disk_path: Some(disk_guard.device()),
        vcpu_count: db_size.vcpu_count,
        mem_size_mib: db_size.mem_size_mib,
        tap_device: Some(alloc.tap_device.clone()),
        guest_mac: Some(alloc.mac.clone()),
        guest_ip: Some(alloc.ip.clone()),
        gateway_ip: Some("172.16.0.1".to_string()),
        vsock_cid: None,
        runtime_cgroup_parent: Some(PathBuf::from(RUNTIME_CGROUP_PARENT)),
    };
    // On start failure, release the fenced disk AWAITED (not via the Drop backstop) so an immediate
    // redeploy/re-wake can't race a fire-and-forget cleanup into a transient LeaseHeld/RwoUnsafe.
    let mut vm = match VmInstance::start(&db_id, &config, &runtime_dir).await {
        Ok(vm) => vm,
        Err(e) => {
            disk_guard.release().await;
            return Err(e);
        }
    };

    // Commit-to-Running: record the FC pid as the disk writer (FATAL — mirrors the app commit),
    // disarm the guard, and insert into the platform maps under the rendered id.
    let mut plat = platform.lock().await;
    let fc_pid = vm.pid();
    let (loop_dev, lease_epoch) = {
        if let Some(pid) = fc_pid
            && let Err(e) = dd.set_writer_pid(&db_id, disk_guard.token(), pid).await
        {
            drop(plat);
            let _ = vm.stop().await;
            disk_guard.release().await;
            return Err(anyhow::anyhow!("commit set_writer_pid {db_id}: {e}"));
        }
        let dev = disk_guard.device().to_string_lossy().into_owned();
        let epoch = disk_guard.token().epoch;
        plat.disk_tokens.insert(db_id.clone(), disk_guard.disarm());
        (Some(dev), Some(epoch))
    };
    plat.vms.insert(db_id.clone(), vm);
    plat.vm_states.insert(db_id.clone(), VmLifecycle::Running);
    plat.vm_incarnations.commit(&db_id);
    let ran_hash = plat.base_rootfs_hash.clone();
    plat.vm_rootfs_hashes
        .insert(db_id.clone(), ran_hash.clone());
    plat.wake_failures.remove(&db_id);
    // The DB VM's snapshot version token is the BASE project's deploy version: its metadata image is
    // rewritten every deploy (like the app's), so its snapshot is valid within a deploy version and
    // invalidated on redeploy (fail-open to a cold boot from the persistent data disk).
    let deployment_version = plat
        .store
        .get_project(project_id)
        .ok()
        .flatten()
        .and_then(|p| p.current_version);
    drop(plat);

    // Re-adoption record for the DB VM (role Db, derived from the rendered id); removed on teardown.
    write_handoff_record(
        &runtime_dir,
        &db_id,
        fc_pid,
        &alloc,
        loop_dev,
        lease_epoch,
        ran_hash,
        deployment_version,
    );

    // The DB VM is NOT proxy-routed (it's reached host-mediated); just wait for its agent to serve.
    wait_for_agent(&alloc.ip).await?;
    info!(project = %project_id, db_vm = %db_id, ip = %alloc.ip, "DB VM ready");
    Ok(())
}

/// The DB-VM analogue of [`wait_for_route`]: a non-driver DB-reach request waits for the elected
/// wake driver to bring the DB VM to `Running`, then resolves its IP from the allocation (the DB VM
/// is never in the routing table — see the `wake_project_inner` commit). Fast-fails the moment the
/// driver leaves `Waking`/`Running` without success, so the reach caller retries promptly.
pub(crate) async fn wait_for_db_vm_running(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
) -> Result<String> {
    for _ in 0..150 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let p = platform.lock().await;
        match p.vm_states.get(project_id) {
            Some(VmLifecycle::Running) => {
                if let Ok(Some(a)) = p.store.get_vm_allocation(project_id) {
                    return Ok(a.ip);
                }
                drop(p);
                anyhow::bail!("DB VM {project_id} running but has no allocation");
            }
            Some(VmLifecycle::Waking) => {}
            _ => {
                drop(p);
                anyhow::bail!("wake of DB VM {project_id} did not complete; retry");
            }
        }
    }
    anyhow::bail!("timed out waiting for DB VM {project_id} to wake");
}
