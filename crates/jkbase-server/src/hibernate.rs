//! Hibernation: drop a running VM's routes, snapshot it, release its data disk, and leave it
//! wakeable. An idle VM that somebody wants meanwhile, or whose snapshot fails, runs on
//! ([`crate::sleeps`]); one is force-stopped if its agent is wedged, if it must stop and can't be
//! snapshotted, if Firecracker can't snapshot it any more, or leaves somebody waiting for too long.
//! Races with a concurrent redeploy, teardown or self-fence are settled through the VM incarnation
//! marker.

use crate::agent_client::{agent_alive, sync_agent};
use crate::data_disk::{close_pin, release_data_disk};
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle, settle_superseded_hibernate};
use crate::sleeps::{Calls, GetUp, take_snapshot};
use crate::snapshot_single_use::{
    deployment_version, new_snapshot_dir, publish_snapshot, snapshots_root,
};
use crate::teardown::force_stop_and_cleanup;
use crate::{handoff, vm_identity};
use anyhow::Result;
use jkbase_common::routing::drop_vm_routes;
use jkbase_common::vm_paths;
use jkbase_control::store::{ProjectState, SnapshotMeta};
use jkbase_orch::vm::VmInstance;
use jkbase_orch::vm::snapshot::{Hung, files_in};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::info;

/// Why a VM is put to sleep, which decides whether that can be called off.
pub(crate) enum Why<'a> {
    /// Nobody uses it. Whoever wants it before it sleeps has it back, and so does everybody if the
    /// snapshot fails. `held` says of a VM id whether something live but silent keeps it awake
    /// ([`crate::keep_warm::held_awake`], §5/§3(d)).
    Idle {
        held: &'a (dyn Fn(&str) -> bool + Send + Sync),
    },
    /// Shutdown, over quota, the L4 kill switch: it stops, asleep or without a snapshot, whatever is
    /// connected to it, and within about a minute.
    MustStop,
}

/// All that a VM which must stop gets for its snapshot. The shutdown's budget counts on it.
const MUST_STOP_WITHIN: Duration = Duration::from_secs(60);

/// Kill `vm` and wait until it is dead, however long that takes: a Firecracker that waits for the disk
/// dies only when the disk answers, and its data disk must not be another VM's before. Whoever wants
/// the VM can't have it sooner either way.
///
/// A mail VM is tried once: [`crate::mail_vm::force_stop`], next, wants its own proof of the death, cuts
/// off one without it and keeps its disk.
async fn stop_for_good(vm: &mut VmInstance) {
    while let Err(e) = vm.stop().await {
        tracing::error!(project = %vm.id, error = format!("{e:#}"), "stopping the VM failed");
        if !vm.alive() || vm_identity::split_vm_id(&vm.id).1 == vm_identity::VmRole::Mail {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub(crate) async fn hibernate_project(
    project_id: &str,
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    shipper: Arc<LogShipper>,
    why: Why<'_>,
) -> Result<()> {
    let idle = matches!(why, Why::Idle { .. });
    let r = fall_asleep(project_id, &platform, &routing, shipper, why).await;
    if idle {
        platform.lock().await.sleeps.end(project_id);
    }
    r
}

async fn fall_asleep(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
    routing: &jkbase_proxy::RoutingTable,
    shipper: Arc<LogShipper>,
    why: Why<'_>,
) -> Result<()> {
    let mut plat = platform.lock().await;

    match (plat.vm_states.get(project_id), &why) {
        (Some(VmLifecycle::Running), _) => {}
        // An idle VM's sleep, which could still have ended with the VM running.
        (Some(VmLifecycle::Hibernating), Why::MustStop) => {
            plat.sleeps.must_stop(project_id);
            return Ok(());
        }
        _ => anyhow::bail!("project {project_id} is not running"),
    }
    let calls = match why {
        // Re-check under the platform lock what the idle loop read without it: a DB relay or mail
        // session may have appeared since (both are reserved before their wake, so a racing
        // connection is already counted here), or an L4 flow been promoted, and the VM would be
        // snapshotted out from under a live connection. One that comes later finds the VM
        // falling asleep, and its wake calls the sleep off.
        // Nor one that a deploy has just started: it is `Running` before it answers. A deploy that
        // begins later waits for the VM, and calls the sleep off.
        Why::Idle { held } => {
            if held(project_id)
                || plat
                    .deploying
                    .contains(vm_identity::split_vm_id(project_id).0)
            {
                return Ok(());
            }
            let Some(calls) = plat.sleeps.begin(project_id) else {
                return Ok(());
            };
            Some(calls)
        }
        Why::MustStop => None,
    };
    plat.vm_states
        .insert(project_id.to_string(), VmLifecycle::Hibernating);

    // Remove from the routes fast-path first (new requests will trigger wake).
    // Leave the domain map intact so hibernated hosts still resolve + wake.
    drop_vm_routes(&mut *routing.write().await, project_id);

    let mut vm = match plat.vms.remove(project_id) {
        Some(vm) => vm,
        None => {
            plat.vm_states
                .insert(project_id.to_string(), VmLifecycle::Running);
            anyhow::bail!("no VM instance for {project_id}");
        }
    };
    // Pin the incarnation we're hibernating: we drop the lock below for the pause+snapshot, and
    // every later state write (here and in `force_stop_and_cleanup`) is gated on it still being
    // current — a supersede in that window owns the id's state from then on, not us.
    let incarnation = plat.vm_incarnations.capture(project_id);

    // VM re-adoption §6/R4: remove the handoff record FIRST — before the pause below — so even a
    // SIGKILL of this server mid-snapshot can't leave a PAUSED FC that the next start would
    // re-adopt as "running" (the paused-FC-resurrection hole). Decoupled from the disk_tokens
    // clear, which is in the SECOND lock after the pause. The teardown paths that have no pause
    // (force-stop / self-fence / teardown) remove it beside their disk_tokens clear instead.
    let run_dir = vm_paths::run(&plat.data_dir, project_id);
    let record = handoff::read_strict(&run_dir, project_id);
    handoff::remove(&run_dir, project_id);

    // A fresh directory per hibernation, never a previous snapshot's (see
    // [`crate::snapshot_single_use`]): a restored guest may still map the last one's mem file.
    let snapshot_root = snapshots_root(&plat.data_dir, project_id);
    let snapshot_dir = new_snapshot_dir(&snapshot_root);
    let agent_ip = plat
        .store
        .get_vm_allocation(project_id)
        .ok()
        .flatten()
        .map(|a| a.ip);
    drop(plat);

    // Pre-pause wedge detection: if the agent is unreachable/wedged, skip the
    // flush + pause/snapshot entirely and go straight to a clean force-stop. A
    // wedged guest can't complete a Firecracker Pause+snapshot anyway, and
    // attempting it is what produces the "failed to pause VM" stall.
    let wedged = match &agent_ip {
        Some(ip) => !agent_alive(ip).await,
        None => true, // no allocation/ip -> nothing to pause cleanly
    };
    // One that must not be snapshotted yet is stopped too, once its agent has written out.
    let wedged = wedged || {
        let ip = agent_ip.as_deref().unwrap_or_default();
        let unready = !crate::mail_vm::may_snapshot(project_id, ip).await;
        if unready {
            sync_agent(ip).await;
        }
        unready
    };
    if wedged {
        tracing::warn!(project = %project_id, "agent unreachable/wedged (or a mail VM not ready), force-stopping instead of hibernating");
        // Kill OUR FC synchronously-to-death first (as the snapshot-failure arms do): the cleanup
        // below finds no `vms` handle (we took it) and stands down entirely if we've been
        // superseded, so it can't be relied on to reap this FC — and a bare drop() of an Adopted
        // survivor wouldn't kill it at all.
        stop_for_good(&mut vm).await;
        force_stop_and_cleanup(project_id, platform, Some(incarnation)).await;
        return Ok(());
    }

    // Final flush of the agent's buffer before we pause it. Bounded so a wedged
    // agent (that passed the probe but then stalls) can't block shutdown.
    if let Some(ip) = &agent_ip {
        let _ = tokio::time::timeout(Duration::from_secs(3), shipper.ship(project_id, ip)).await;
    }

    let never = Calls::default();
    let heard = calls.as_ref().unwrap_or(&never);
    // Never again a snapshot of this one, so it sleeps without: the next visitor boots it afresh.
    // Stopping a healthy VM is right here because the alternative is to keep an idle one in memory
    // for ever, and it comes when nobody uses the VM, its files written out. Somebody who wants it
    // by now still has it back.
    if vm.out_of_step() {
        let synced = async {
            if let Some(ip) = &agent_ip {
                sync_agent(ip).await;
            }
        };
        let unwanted = tokio::select! {
            biased;
            () = heard.wanted() => false,
            () = synced => true,
        };
        if unwanted {
            tracing::warn!(project = %project_id, "the VM can't be snapshotted any more; stopping it");
            stop_for_good(&mut vm).await;
            force_stop_and_cleanup(project_id, platform, Some(incarnation)).await;
            return Ok(());
        }
    }

    let size = vm_identity::vm_size_for(vm_identity::split_vm_id(project_id).1);
    let room = platform.lock().await.sleeps.room(size.mem_size_mib);
    let taken = match &calls {
        Some(_) => take_snapshot(&vm, &snapshot_dir, room, heard).await,
        // Bounded so one bad VM can't stall the drain of the rest.
        None => {
            let take = take_snapshot(&vm, &snapshot_dir, room, heard);
            tokio::time::timeout(MUST_STOP_WITHIN, take)
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("not done within {MUST_STOP_WITHIN:?}")))
        }
    };
    if let Err(e) = taken {
        // A hung one would keep whoever waits for this waiting, for nothing.
        if let Some(calls) = &calls
            && !e.is::<Hung>()
        {
            let up = GetUp {
                project_id,
                platform,
                routing,
                incarnation,
                record,
                agent_ip: agent_ip.as_deref(),
                calls,
            };
            match up.resume(&vm).await {
                Ok(()) => match up.run_on(vm).await {
                    Ok(()) => {
                        info!(project = %project_id, reason = format!("{e:#}"), "VM kept awake");
                        let _ = tokio::fs::remove_dir_all(&snapshot_dir).await;
                        return Ok(());
                    }
                    Err(given_back) => vm = given_back,
                },
                Err(e) => {
                    tracing::error!(project = %project_id, error = format!("{e:#}"), "VM didn't resume");
                }
            }
        }
        tracing::error!(project = %project_id, error = format!("{e:#}"), "hibernate failed, force-stopping");
        // stop() is synchronous-to-death for BOTH variants; a bare drop() would NOT kill an
        // Adopted survivor (its Drop is a no-op), leaving force_stop to detach the loop under a
        // live FC. Kill here so the FC is gone before force_stop releases the disk.
        stop_for_good(&mut vm).await;
        force_stop_and_cleanup(project_id, platform, Some(incarnation)).await;
        let _ = tokio::fs::remove_dir_all(&snapshot_dir).await;
        return Ok(());
    }
    // From here on it sleeps: nothing calls this off any more. The snapshot is whole, on the disk
    // and nowhere recorded, so it can't be restored before the VM is dead.
    let disk = platform.lock().await.data_disk.clone();
    let ended = async {
        vm.end_paused().await?;
        close_pin(&disk, project_id).await
    };
    if let Err(e) = ended.await {
        tracing::error!(project = %project_id, error = %e, "hibernate failed, force-stopping");
        stop_for_good(&mut vm).await;
        force_stop_and_cleanup(project_id, platform, Some(incarnation)).await;
        return Ok(());
    }
    let (snapshot_path, mem_file_path) = files_in(&snapshot_dir);

    let mut plat = platform.lock().await;

    // Superseded mid-snapshot (redeploy / teardown / self-fence retired our incarnation while the
    // lock was down): the id's disk token, VM handle, lifecycle and snapshot meta are no longer
    // ours. Our FC is already dead (hibernate kills it), so touch nothing else — releasing the token
    // would detach a newer live FC's disk, and `Hibernated` + this snapshot would clobber its
    // `Running` and later restore stale RAM against its disk. The snapshot files we just wrote
    // are inert without meta (a wake only restores via meta); the next hibernate collects them.
    if !plat.vm_incarnations.is_current(project_id, incarnation) {
        tracing::warn!(project = %project_id,
            "VM superseded mid-hibernate; leaving the newer incarnation's state untouched");
        settle_superseded_hibernate(&mut plat, project_id);
        return Ok(());
    }

    // The VM is down (hibernate killed the FC); release its data-disk hold NOW —
    // before persisting snapshot meta — so a persistence error can't leak the lease
    // (which would wedge the project in Hibernating + LeaseHeld on the next wake). The
    // image file persists; the next wake re-fences + the restore patches the drive.
    if let Some(token) = plat.disk_tokens.remove(project_id) {
        let dd = plat.data_disk.clone();
        let ls = plat.lease.clone();
        release_data_disk(&dd, &ls, project_id, token).await;
    }

    // Stamp the snapshot with what the restore will byte-depend on: the rootfs the VM was
    // ACTUALLY mapped against (NOT the process's current hash — a restored-then-rehibernated VM
    // runs the OLD blob), and the deployment version (gates the metadata image + layers, which
    // are rebuilt-in-place per deploy and snapshot-baked by fixed path). Either being absent on
    // the next wake ⇒ non-viable ⇒ fail open to a clean cold boot. Drop the per-VM hash now: the
    // VM is down.
    let base_rootfs_hash = plat.vm_rootfs_hashes.remove(project_id);
    let deployment_version = deployment_version(&plat.store, &plat.data_dir, project_id);

    // Stamp the snapshot with THIS VM's role-derived size so the restore (which reads these
    // fields back) maps the mem file at the identical geometry — an app VM at App sizing, a
    // dedicated DB VM at DB sizing.
    let meta = SnapshotMeta {
        project_id: project_id.to_string(),
        snapshot_path: snapshot_path.to_string_lossy().to_string(),
        mem_file_path: mem_file_path.to_string_lossy().to_string(),
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        vcpu_count: size.vcpu_count,
        mem_size_mib: size.mem_size_mib,
        base_rootfs_hash,
        deployment_version,
    };
    // Past this point the FC is dead and its disk released, so a store error must not strand the
    // id in `Hibernating` (wakes would time out on it; deploys + boot_db_vm would wait it out and
    // fail): `publish_snapshot` fails OPEN — no snapshot meta ⇒ the next wake cold-boots — and we
    // still settle below. It also collects every older snapshot directory of this VM.
    publish_snapshot(&plat.store, &snapshot_root, &meta).await;

    if let Ok(Some(mut proj)) = plat.store.get_project(project_id) {
        proj.state = ProjectState::Hibernated;
        // A conflict (deleted / re-registered since the read) is dropped: never recreate the row.
        if let Err(e) = plat.store.update_project(&proj) {
            tracing::warn!(project = %project_id, error = %e, "persisting Hibernated project state failed");
        }
    }

    // Keep TAP device and VmAllocation for fast restore
    plat.vm_states
        .insert(project_id.to_string(), VmLifecycle::Hibernated);
    plat.vm_incarnations.retire(project_id);

    info!(project = %project_id, "VM hibernated");
    Ok(())
}

#[cfg(test)]
#[path = "hibernate_onbox.rs"]
mod tests;
