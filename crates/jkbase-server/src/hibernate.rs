//! Hibernation: drop a running VM's routes, snapshot it, release its data disk, and leave it
//! wakeable. An idle VM that somebody wants meanwhile, or whose snapshot fails, runs on
//! ([`crate::sleeps`]); one is force-stopped if its agent is wedged, if it must stop and can't be
//! snapshotted, if Firecracker can't snapshot it any more, or leaves somebody waiting for too long.
//! All of it under the VM's lock ([`crate::vm_lock`]), and what waits for the guest or its
//! Firecracker without the platform lock. Only a self-fence doesn't wait for the VM's lock; that race
//! is settled through the VM incarnation marker.

use crate::agent_client::{Flush, agent_alive, sync_agent};
use crate::data_disk::close_pin;
use crate::deploy::LAST_SYNC;
use crate::disk_sleep::Sleeper;
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::routes::drop_routes;
use crate::sleeps::{Calls, GetUp, take_snapshot};
use crate::snapshot_single_use::{
    deployment_version, new_snapshot_dir, publish_snapshot, snapshots_root,
};
use crate::teardown::force_stop_and_cleanup;
use crate::vm_identity::VmRole;
use crate::vm_lock::VmGuard;
use crate::vm_retire::{take_hold, take_running};
use crate::{earlier_moves, handoff, vm_identity};
use jkbase_common::vm_paths;
use jkbase_control::store::{ProjectState, SnapshotMeta};
use jkbase_orch::vm::VmInstance;
use jkbase_orch::vm::snapshot::{Hung, files_in};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::info;

/// How long the last log fetch may hold up a hibernation, and the sync after it that of a VM which must stop.
const LAST_WORDS: Duration = Duration::from_secs(3);

/// Why a VM is put to sleep, which decides whether that can be called off.
pub(crate) enum Why<'a> {
    /// Nobody uses it. Whoever wants it before it sleeps has it back, and so does everybody if the
    /// snapshot fails. `held` says of a VM id whether it is in use after all: something live but silent
    /// keeps it awake ([`crate::keep_warm::held_awake`], §5/§3(d)), or somebody used it just now.
    Idle {
        held: &'a (dyn Fn(&str) -> bool + Send + Sync),
    },
    /// Shutdown, over quota, the L4 kill switch: it stops, asleep or without a snapshot, whatever is
    /// connected to it, and within about a minute.
    MustStop,
    /// An earlier release started it and its time is over: it stops whoever uses it, unless the operator
    /// put that off meanwhile.
    Replaced,
}

/// All that a VM which must stop gets for its flush and its snapshot, after the logs' [`LAST_WORDS`]. The
/// shutdown's budget counts on it.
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
        if !vm.alive() || vm_identity::split_vm_id(&vm.id).1 == VmRole::Mail {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// [`stop_for_good`], and leave the project asleep without a snapshot. A copy of its `disk` may read on.
async fn end(
    vm: &VmGuard,
    platform: &Mutex<PlatformState>,
    mut fc: VmInstance,
    disk: Option<&Sleeper>,
) {
    stop_for_good(&mut fc).await;
    if let Some(disk) = disk {
        disk.dead();
    }
    force_stop_and_cleanup(vm, platform, None).await;
}

/// What becomes of a VM that was asked to write its files out. An error: it runs on for now, and why.
///
/// One that must stop goes whatever was said, and so does an idle one whose [tries](crate::flush_tries)
/// have run out. `leaves_nothing`: it is stopped without a snapshot. `earlier`: it is of that kind, and
/// the operator may have been promised since that it is let be. A mail VM has rules of its own for
/// when it may sleep ([`crate::mail_vm::may_snapshot`]).
fn after_flush(
    plat: &mut PlatformState,
    id: &str,
    incarnation: u64,
    flush: Flush,
    (leaves_nothing, earlier): (bool, bool),
    why: &Why<'_>,
) -> anyhow::Result<()> {
    let run_out = plat.flush_tries.run_out(id, incarnation, Instant::now());
    if flush == Flush::Confirmed {
        plat.flush_tries.forget(id);
    }
    let unconfirmed =
        flush == Flush::NotConfirmed && vm_identity::split_vm_id(id).1 != VmRole::Mail;
    // It must stop, or was told so since it began to fall asleep.
    if matches!(why, Why::MustStop) || !plat.sleeps.may_run_on(id) {
        if unconfirmed {
            tracing::warn!(project = %id, leaves_nothing, "the VM must stop, though it never confirmed a flush");
        }
        return Ok(());
    }
    if earlier && let Err(why) = earlier_moves::facts(plat, id).may_sleep() {
        anyhow::bail!("not to be stopped yet after all: {why}");
    }
    let Why::Idle { held } = why else {
        if unconfirmed {
            tracing::warn!(project = %id, leaves_nothing, "the VM is replaced, though it never confirmed a flush");
        }
        return Ok(());
    };
    if unconfirmed {
        let (tries, running) = (&mut plat.flush_tries, &plat.vm_incarnations);
        tries.failed(id, incarnation, Instant::now(), |id, of| {
            running.is_current(id, of)
        });
        anyhow::ensure!(run_out, "its flush isn't confirmed; tried again later");
        tracing::warn!(project = %id, leaves_nothing, "the VM goes to sleep, though it never confirmed a flush");
    }
    // Whoever uses one that leaves nothing loses it, and the flush may have taken a while.
    anyhow::ensure!(!leaves_nothing || !held(id), "in use again");
    Ok(())
}

/// [`hibernate_project`] for the loops that serve every app: they don't wait for a VM another
/// operation has. Returns false if one has it; a caller that insists tries again on its next tick.
///
/// A VM that must stop and is falling asleep already is told so instead, and counts as done: it
/// never runs on.
pub(crate) async fn hibernate_if_free(
    project_id: &str,
    platform: &Mutex<PlatformState>,
    routing: &jkbase_proxy::RoutingTable,
    shipper: &LogShipper,
    why: Why<'_>,
) -> bool {
    let vm = {
        let mut plat = platform.lock().await;
        match plat.vm_locks.try_lock(project_id) {
            Some(vm) => vm,
            None if matches!(why, Why::MustStop) && plat.sleeps.must_stop(project_id) => {
                return true;
            }
            None => {
                info!(project = %project_id, "busy, not hibernated now");
                return false;
            }
        }
    };
    hibernate_project(&vm, platform, routing, shipper, why).await;
    true
}

/// Hibernate the VM `vm` is the lock of. One that isn't `Running` (any more) is left as it is.
pub(crate) async fn hibernate_project(
    vm: &VmGuard,
    platform: &Mutex<PlatformState>,
    routing: &jkbase_proxy::RoutingTable,
    shipper: &LogShipper,
    why: Why<'_>,
) {
    let must = matches!(why, Why::MustStop);
    fall_asleep(vm, platform, routing, shipper, why).await;
    if !must {
        platform.lock().await.sleeps.end(vm.id());
    }
}

async fn fall_asleep(
    vm: &VmGuard,
    platform: &Mutex<PlatformState>,
    routing: &jkbase_proxy::RoutingTable,
    shipper: &LogShipper,
    why: Why<'_>,
) {
    let project_id = vm.id();
    let mut plat = platform.lock().await;

    // The caller may have waited for the VM's lock: another hibernation, a deploy that failed or a
    // delete may have come first.
    if plat.vm_states.get(project_id) != Some(&VmLifecycle::Running) {
        return;
    }
    let base = vm_identity::split_vm_id(project_id).0;
    let calls = match &why {
        // Re-check under the platform lock what the idle loop read without it: a DB relay or mail
        // session may have appeared since (both are reserved before their wake, so a racing
        // connection is already counted here), or an L4 flow been promoted, and the VM would be
        // snapshotted out from under a live connection. One that comes later finds the VM
        // falling asleep, and its wake calls the sleep off.
        // Nor the database of a project being deployed, whose app is about to use it.
        // Nor one that somebody queues for: they found no sleep yet to call off.
        Why::Idle { held } => {
            if held(project_id) || plat.deploying.contains(base) || vm.waited_for() {
                return;
            }
            if let Some(why) = earlier_moves::kept_awake(&plat, project_id) {
                info!(project = %project_id, %why, "idle, but not stopped yet");
                return;
            }
            let Some(calls) = plat.sleeps.begin(project_id) else {
                return;
            };
            Some(calls)
        }
        // `None` once the server is ending: then the next one sees to it.
        Why::Replaced => {
            let Some(calls) = plat.sleeps.begin(project_id) else {
                return;
            };
            Some(calls)
        }
        Why::MustStop => None,
    };
    plat.vm_states
        .insert(project_id.to_string(), VmLifecycle::Hibernating);
    // The routes first: new requests trigger a wake.
    drop_routes(routing, project_id).await;

    // A self-fence doesn't wait for the VM's lock: no marker any more says that it killed the VM.
    let incarnation = plat.vm_incarnations.current(project_id);
    let handle = take_running(&mut plat, vm);
    let disk = Sleeper::of(&plat, project_id, handle.as_ref());

    // VM re-adoption §6/R4: remove the handoff record FIRST — before the pause below — so even a
    // SIGKILL of this server mid-snapshot can't leave a PAUSED FC that the next start would
    // re-adopt as "running" (the paused-FC-resurrection hole).
    let run_dir = vm_paths::run(&plat.data_dir, project_id);
    let record = handoff::read_strict(&run_dir, project_id);
    handoff::remove(&run_dir, project_id);

    // A fresh directory per hibernation, never a previous snapshot's (see
    // [`crate::snapshot_single_use`]): a restored guest may still map the last one's mem file.
    let snapshot_root = snapshots_root(&plat.data_dir, project_id);
    let snapshot_dir = new_snapshot_dir(&snapshot_root);
    let alloc = plat.store.get_vm_allocation(project_id).ok().flatten();
    let generation = plat.store.project_generation(base).ok().flatten();
    drop(plat);

    let (mut fc, incarnation) = match (handle, incarnation) {
        (Some(fc), Some(incarnation)) => (fc, incarnation),
        (handle, _) => {
            // `Running` without a live VM, under its lock: left by a panic or a fence.
            tracing::error!(project = %project_id, "no live VM to hibernate; cleaning up");
            force_stop_and_cleanup(vm, platform, handle).await;
            return;
        }
    };

    // Pre-pause wedge detection: if the agent is unreachable/wedged, skip the
    // flush + pause/snapshot entirely and go straight to a clean force-stop. A
    // wedged guest can't complete a Firecracker Pause+snapshot anyway, and
    // attempting it is what produces the "failed to pause VM" stall.
    let alive = match alloc {
        Some(a) if agent_alive(&a.ip).await => Some(a.ip),
        _ => None,
    };
    let agent_ip = match alive {
        Some(ip) if crate::mail_vm::may_snapshot(project_id, &ip).await => ip,
        alive => {
            // `tools/backup-watch/watch.py` counts forced stops by this text, whichever of the two it is.
            tracing::warn!(project = %project_id, "agent unreachable/wedged (or a mail VM not ready), force-stopping instead of hibernating");
            // One that must not be snapshotted yet is stopped once its agent has written out.
            if let Some(ip) = alive {
                sync_agent(&ip, LAST_SYNC).await;
            }
            end(vm, platform, fc, disk.as_ref()).await;
            return;
        }
    };

    let earlier = {
        let plat = platform.lock().await;
        plat.sleeps.is_of_earlier_kind(&fc)
    };
    // No snapshot is ever made of an earlier kind: the VM that starts after it, launched as all are,
    // couldn't load it. So it sleeps without, and the next visitor boots it afresh. Stopping a healthy VM
    // is right here because the alternative is to keep an idle one in memory for ever, and it comes
    // when nobody uses the VM, its files written out. Somebody who wants it by now still has it back.
    // The same for one that can't leave a copy's live device, as its guest is owed a write error: the
    // sync below still tells it.
    let no_snapshot = earlier
        || fc.out_of_step()
        || match &disk {
            Some(disk) => disk.is_stuck().await,
            None => false,
        };
    // Final fetch of the agent's log buffer, then a flush of the guest's dirty pages to its disk, before we
    // pause it. Nothing comes between the flush and the end, as a busy guest writes on meanwhile. Both are
    // bounded, so that a wedged agent (that passed the probe but then stalls) can't block shutdown.
    let began = tokio::time::Instant::now();
    let never = Calls::default();
    // Visitors don't keep one that is replaced: they get the next.
    let heard = match &why {
        Why::Idle { .. } => calls.as_ref().unwrap_or(&never),
        Why::MustStop | Why::Replaced => &never,
    };
    // Nobody waits for an idle one's: whoever wants it calls the sleep off.
    let sync_wait = match calls.is_none() && !no_snapshot {
        true => LAST_WORDS,
        false => LAST_SYNC,
    };
    let last_words = async {
        let _ = tokio::time::timeout(LAST_WORDS, shipper.ship(project_id, &agent_ip)).await;
        sync_agent(&agent_ip, sync_wait).await
    };
    let (unconfirmed, sleeps) = tokio::select! {
        biased;
        () = heard.wanted() => (true, Err(anyhow::anyhow!("wanted again"))),
        flush = last_words => {
            let plat = &mut *platform.lock().await;
            let sleeps = after_flush(plat, project_id, incarnation, flush, (no_snapshot, earlier), &why);
            (flush == Flush::NotConfirmed, sleeps)
        }
    };
    if no_snapshot && sleeps.is_ok() {
        // In full what is lost with it, if anything is.
        tracing::warn!(project = %project_id, earlier, unconfirmed, "the VM isn't to be snapshotted any more; stopping it");
        end(vm, platform, fc, disk.as_ref()).await;
        return;
    }

    // The snapshot is as large as THIS VM, and is stamped so: its restore gives the next jail that size.
    // The role's, where the VM can't say.
    let size = vm_identity::vm_size_for(vm_identity::split_vm_id(project_id).1);
    let mem_size_mib = fc.mem_mib().unwrap_or(size.mem_size_mib);
    let (rooms, writer) = {
        let sleeps = &platform.lock().await.sleeps;
        (sleeps.rooms, sleeps.writing.begin(project_id))
    };
    let (snapshot, disk_of) = (&snapshot_dir, disk.as_ref());
    let take = async {
        sleeps?;
        let room = (rooms, mem_size_mib);
        take_snapshot(&fc, snapshot, room, heard, disk_of, writer.clone()).await
    };
    let taken = match &calls {
        Some(_) => take.await,
        // Bounded so one bad VM can't stall the drain of the rest.
        None => tokio::time::timeout_at(began + LAST_WORDS + MUST_STOP_WITHIN, take)
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("not done within {MUST_STOP_WITHIN:?}"))),
    };
    let on_disk = match taken {
        Ok(on_disk) => on_disk,
        Err(e) => {
            // A hung one would keep whoever waits for this waiting, for nothing.
            if calls.is_some() && !e.is::<Hung>() {
                let up = GetUp {
                    vm,
                    platform,
                    routing,
                    incarnation,
                    record,
                    agent_ip: &agent_ip,
                    generation,
                    calls: heard,
                    disk: disk.as_ref(),
                };
                match up.resume(&fc).await {
                    Ok(()) => match up.run_on(fc).await {
                        Ok(()) => {
                            info!(project = %project_id, reason = format!("{e:#}"), "VM kept awake");
                            let _ = tokio::fs::remove_dir_all(&snapshot_dir).await;
                            return;
                        }
                        Err(given_back) => fc = given_back,
                    },
                    Err(e) => {
                        tracing::error!(project = %project_id, error = format!("{e:#}"), "VM didn't resume");
                    }
                }
            }
            tracing::error!(project = %project_id, error = format!("{e:#}"), "hibernate failed, force-stopping");
            end(vm, platform, fc, disk.as_ref()).await;
            let _ = tokio::fs::remove_dir_all(&snapshot_dir).await;
            return;
        }
    };
    // From here on it sleeps: nothing calls this off any more. The snapshot is whole, on the disk
    // and nowhere recorded, so it can't be restored before the VM is dead.
    drop(writer);
    let disks = platform.lock().await.data_disk.clone();
    let ended = async {
        fc.end_paused(on_disk, mem_size_mib).await?;
        close_pin(&disks, project_id).await
    };
    if let Err(e) = ended.await {
        tracing::error!(project = %project_id, error = format!("{e:#}"), "hibernate failed, force-stopping");
        end(vm, platform, fc, disk.as_ref()).await;
        let _ = tokio::fs::remove_dir_all(&snapshot_dir).await;
        return;
    }
    let (snapshot_path, mem_file_path) = files_in(&snapshot_dir);

    if let Some(disk) = &disk {
        disk.dead();
    }

    let mut plat = platform.lock().await;
    // Fenced meanwhile: the disk's lease is lost and another host may write it, so this RAM must
    // never be restored against it. The files are inert without a record; the next hibernation
    // collects them.
    if !plat.vm_incarnations.is_current(project_id, incarnation) {
        drop(plat);
        tracing::warn!(project = %project_id, "VM fenced mid-hibernate; its snapshot is dropped");
        force_stop_and_cleanup(vm, platform, None).await;
        return;
    }
    // The VM is down (hibernate killed the FC). Its hold goes in the same breath as that check: a
    // fence after it finds no token.
    let hold = take_hold(&mut plat, vm);
    plat.vm_ends.asleep(project_id);
    plat.vm_incarnations.retire(project_id);
    // Stamp the snapshot with what the restore will byte-depend on: the rootfs the VM was
    // ACTUALLY mapped against (NOT the process's current hash — a restored-then-rehibernated VM
    // runs the OLD blob), and the deployment version (gates the metadata image + layers, which
    // are rebuilt-in-place per deploy and snapshot-baked by fixed path). Either being absent on
    // the next wake ⇒ non-viable ⇒ fail open to a clean cold boot. Drop the per-VM hash now: the
    // VM is down.
    let ran = plat.vm_rootfs_hashes.remove(project_id);
    // Which field it is in says how the snapshot is restored: [`crate::wake::snapshot_restore_decision`].
    let (base_rootfs_hash, rootfs_hash_v2) = match vm_identity::split_vm_id(project_id).1 {
        VmRole::App | VmRole::Db => (None, ran),
        VmRole::Mail => (ran, None),
    };
    let (store, data_dir) = (plat.store.clone(), plat.data_dir.clone());
    drop(plat);

    // Before the snapshot's record, so that a failure there can't leak the lease (which would fail
    // the next wake on LeaseHeld). The image file persists; the next wake re-fences + the restore
    // patches the drive.
    hold.release().await;

    let deployment_version = deployment_version(&store, &data_dir, project_id);

    let meta = SnapshotMeta {
        project_id: project_id.to_string(),
        snapshot_path: snapshot_path.to_string_lossy().to_string(),
        mem_file_path: mem_file_path.to_string_lossy().to_string(),
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        vcpu_count: size.vcpu_count,
        mem_size_mib,
        base_rootfs_hash,
        rootfs_hash_v2,
        deployment_version,
        unconfirmed,
    };
    // Past this point the FC is dead and its disk released, so a store error must not strand the
    // id in `Hibernating` (wakes would time out on it): `publish_snapshot` fails OPEN — no snapshot
    // meta ⇒ the next wake cold-boots — and we still settle below. It also collects every older
    // snapshot directory of this VM.
    publish_snapshot(&store, &snapshot_root, &meta).await;

    let mut plat = platform.lock().await;
    if let Ok(Some(proj)) = plat.store.get_project(project_id) {
        // A conflict (deleted / re-registered since the read) is dropped: never recreate the row.
        if let Err(e) = plat
            .store
            .set_project_state(&proj, ProjectState::Hibernated)
        {
            tracing::warn!(project = %project_id, error = %e, "persisting Hibernated project state failed");
        }
    }

    // Keep TAP device and VmAllocation for fast restore
    plat.vm_states
        .insert(project_id.to_string(), VmLifecycle::Hibernated);

    info!(project = %project_id, "VM hibernated");
}

#[cfg(test)]
#[path = "hibernate_tests.rs"]
mod races;

#[cfg(test)]
#[path = "hibernate_onbox.rs"]
mod tests;
