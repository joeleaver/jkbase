//! Hibernation: drop a running VM's routes, snapshot it (or force-stop it when its agent is wedged
//! or the snapshot fails), release its data disk, and leave it wakeable. All of it under the VM's
//! lock ([`crate::vm_lock`]), and what waits for the guest or its Firecracker without the platform
//! lock.

use crate::agent_client::{agent_alive, sync_agent};
use crate::disk_moves::Sleeper;
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::routes::drop_routes;
use crate::snapshot_single_use::{new_snapshot_dir, publish_snapshot, snapshots_root};
use crate::teardown::force_stop_and_cleanup;
use crate::vm_lock::VmGuard;
use crate::vm_retire::{take_hold, take_running};
use crate::{handoff, vm_identity};
use jkbase_control::store::{ProjectState, SnapshotMeta};
use jkbase_proxy::db_relay::DbRelayRegistry;
use jkbase_proxy::l4_plane::L4Plane;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::info;

/// How long the last log fetch and sync may hold up a hibernation.
const LAST_WORDS: Duration = Duration::from_secs(3);

/// [`hibernate_project`] for the loops that serve every app: they don't wait for a VM another
/// operation has. Returns whether it was free; a caller that insists tries again on its next tick.
pub(crate) async fn hibernate_if_free(
    project_id: &str,
    platform: &Mutex<PlatformState>,
    routing: &jkbase_proxy::RoutingTable,
    shipper: &LogShipper,
    db_registry: Option<&Arc<DbRelayRegistry>>,
    l4_plane: Option<&Arc<L4Plane>>,
) -> bool {
    let vm = platform.lock().await.vm_locks.try_lock(project_id);
    let Some(vm) = vm else {
        info!(project = %project_id, "busy, not hibernated now");
        return false;
    };
    hibernate_project(&vm, platform, routing, shipper, db_registry, l4_plane).await;
    true
}

/// Hibernate the VM `vm` is the lock of. One that isn't `Running` (any more) is left as it is.
pub(crate) async fn hibernate_project(
    vm: &VmGuard,
    platform: &Mutex<PlatformState>,
    routing: &jkbase_proxy::RoutingTable,
    shipper: &LogShipper,
    // Idle-path callers pass the DB relay registry + L4 plane so we can re-check for a LIVE
    // managed-DB relay / L4 established flow UNDER the platform lock (§5/§3(d)); shutdown/quota
    // callers pass `None` — those paths hibernate regardless (relays are force-closed on drain;
    // over-quota must win).
    db_registry: Option<&Arc<DbRelayRegistry>>,
    l4_plane: Option<&Arc<L4Plane>>,
) {
    let project_id = vm.id();
    let mut plat = platform.lock().await;

    // The caller may have waited for the VM's lock: another hibernation, a deploy that failed or a
    // delete may have come first.
    if plat.vm_states.get(project_id) != Some(&VmLifecycle::Running) {
        return;
    }
    let base = vm_identity::base_project_id(project_id);
    // §5: re-check under the platform lock that no live DB relay appeared since the idle loop's
    // UNLOCKED conn_count read (db_ingress reserves the relay before its wake, so a racing
    // connection is already counted here) — otherwise a byte-silent realtime subscription would be
    // hibernated out from under itself. A relay that slips in during this function's own critical
    // section instead fails its bounded connect and the client retries, waking the VM cleanly.
    if db_registry.is_some_and(|r| r.conn_count(base) > 0) {
        return;
    }
    // §3(d): symmetric L4 re-check — an ESTABLISHED L4 flow that promoted since the idle loop's
    // unlocked read keeps the VM warm, so a live UDP session isn't snapshotted mid-stream.
    // Provisional flows deliberately don't count (they can't pin warm).
    if l4_plane.is_some_and(|p| p.conn_count(base) > 0) {
        return;
    }
    plat.vm_states
        .insert(project_id.to_string(), VmLifecycle::Hibernating);
    // The routes first: new requests trigger a wake.
    drop_routes(&plat, routing, project_id).await;

    // A self-fence doesn't wait for the VM's lock: no marker any more says that it killed the VM.
    let incarnation = plat.vm_incarnations.current(project_id);
    let handle = take_running(&mut plat, vm);

    // VM re-adoption §6/R4: remove the handoff record FIRST — before the pause below — so even a
    // SIGKILL of this server mid-snapshot can't leave a PAUSED FC that the next start would
    // re-adopt as "running" (the paused-FC-resurrection hole).
    let run_dir = plat.data_dir.join("run");
    handoff::remove(&run_dir, project_id);

    // A fresh directory per hibernation, never a previous snapshot's (see
    // [`crate::snapshot_single_use`]): a restored guest may still map the last one's mem file.
    let snapshot_root = snapshots_root(&plat.data_dir, project_id);
    let snapshot_dir = new_snapshot_dir(&snapshot_root);
    let alloc = plat.store.get_vm_allocation(project_id).ok().flatten();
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
    let agent_ip = match alloc {
        Some(a) if agent_alive(&a.ip).await => a.ip,
        _ => {
            tracing::warn!(project = %project_id, "agent unreachable/wedged, force-stopping instead of hibernating");
            force_stop_and_cleanup(vm, platform, Some(fc)).await;
            return;
        }
    };

    // Final flush of the agent's buffer, and of the guest's dirty pages to its disk, before we pause
    // it. At once and bounded, so that a wedged agent (that passed the probe but then stalls) can't
    // block shutdown.
    let last_logs = tokio::time::timeout(LAST_WORDS, shipper.ship(project_id, &agent_ip));
    let _ = tokio::join!(last_logs, sync_agent(&agent_ip, LAST_WORDS));

    // Bound pause+snapshot so one bad VM can't stall the drain of the rest. The
    // budget is generous because snapshotting a 1 GiB mem file is legit slow I/O
    // (Pause itself is sub-second). Any timeout or error -> clean force-stop.
    let copies = platform.lock().await.data_disk.copies().cloned();
    let sleeper = match (fc.process(), &copies) {
        (Some(fc), Some(copies)) => Some(Sleeper::new(copies, project_id, fc, &run_dir)),
        _ => None,
    };
    let disk = async {
        match &sleeper {
            Some(s) => s.leave_live().await,
            None => Ok(None),
        }
    };
    let snapshot = fc.hibernate_from(&snapshot_dir, disk);
    let snapshot = tokio::time::timeout(Duration::from_secs(60), snapshot);
    let (snapshot_path, mem_file_path) = match snapshot.await {
        Ok(Ok(paths)) => paths,
        failed => {
            let why = match failed {
                Ok(Err(e)) => format!("{e:#}"),
                _ => "timed out (VM wedged)".into(),
            };
            tracing::error!(project = %project_id, error = %why, "hibernate failed, force-stopping");
            force_stop_and_cleanup(vm, platform, Some(fc)).await;
            return;
        }
    };

    // Its Firecracker is dead: a copy may read on, and the next boot use its device.
    if let Some(copies) = &copies {
        copies.on_loop(project_id, false);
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
    plat.vm_incarnations.retire(project_id);
    // Stamp the snapshot with what the restore will byte-depend on: the rootfs the VM was
    // ACTUALLY mapped against (NOT the process's current hash — a restored-then-rehibernated VM
    // runs the OLD blob), and the deployment version (gates the metadata image + layers, which
    // are rebuilt-in-place per deploy and snapshot-baked by fixed path). Either being absent on
    // the next wake ⇒ non-viable ⇒ fail open to a clean cold boot. Drop the per-VM hash now: the
    // VM is down.
    let base_rootfs_hash = plat.vm_rootfs_hashes.remove(project_id);
    let store = plat.store.clone();
    drop(plat);

    // Before the snapshot's record, so that a failure there can't leak the lease (which would fail
    // the next wake on LeaseHeld). The image file persists; the next wake re-fences + the restore
    // patches the drive.
    hold.release().await;

    // Version-gate token from the BASE project (a DB VM has no project row of its own), so a DB
    // VM's snapshot is stamped with — and on wake compared against — the same deploy version its
    // metadata image was built at, keeping fast-restore viable within a deploy version.
    let deployment_version = store
        .get_project(base)
        .ok()
        .flatten()
        .and_then(|p| p.current_version);

    // Stamp the snapshot with THIS VM's role-derived size so the restore (which reads these
    // fields back) maps the mem file at the identical geometry — an app VM at App sizing, a
    // dedicated DB VM at DB sizing.
    let snap_size = vm_identity::vm_size_for(vm_identity::split_vm_id(project_id).1);
    let meta = SnapshotMeta {
        project_id: project_id.to_string(),
        snapshot_path: snapshot_path.to_string_lossy().to_string(),
        mem_file_path: mem_file_path.to_string_lossy().to_string(),
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        vcpu_count: snap_size.vcpu_count,
        mem_size_mib: snap_size.mem_size_mib,
        base_rootfs_hash,
        deployment_version,
    };
    // Past this point the FC is dead and its disk released, so a store error must not strand the
    // id in `Hibernating` (wakes would time out on it): `publish_snapshot` fails OPEN — no snapshot
    // meta ⇒ the next wake cold-boots — and we still settle below. It also collects every older
    // snapshot directory of this VM.
    publish_snapshot(&store, &snapshot_root, &meta).await;

    let mut plat = platform.lock().await;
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

    info!(project = %project_id, "VM hibernated");
}

#[cfg(test)]
#[path = "hibernate_tests.rs"]
mod races;

#[cfg(test)]
mod tests {
    use crate::data_disk::release_data_disk;
    use crate::db_vm::boot_db_vm;
    use crate::ha_lease::DISK_LEASE_TTL;
    use crate::platform::Incarnations;
    use crate::rootfs_cas;
    use crate::tap::teardown_tap;
    use crate::vm_runtime::reap_firecracker;
    use crate::wake::wake_project;
    use jkbase_common::config::PlatformEgress;
    use jkbase_control::logstore::LogStore;
    use jkbase_control::store::{ProjectState, Store};
    use jkbase_proxy::DomainMap;
    use jkbase_substrate::{FlockLease, LocalLoop};
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::tap::run_cmd;
    use std::path::PathBuf;

    /// On-box, real Firecracker: a dedicated-DB redeploy (`boot_db_vm`) lands while the DB VM is
    /// mid-`hibernate_project` (paused FC still mapping the disk), and waits for its lock. The result must be ONE coherent incarnation: the new DB VM `Running`, its VM
    /// handle + disk token present, that token still the live lease holder, the disk attached
    /// exactly once, exactly one FC for the id, its agent serving, and no snapshot meta that a
    /// later wake could restore over it. Pre-fix this broke: the supersede released the paused
    /// FC's token, the fence reaped it, and hibernate's cleanup then tore down the new boot.
    ///
    ///   cargo test -p jkbase-server --no-run
    ///   sudo env JKB_DATA=/abs/.firecracker JKB_FC_RELEASE=/abs/.firecracker/release-v1.15.1-x86_64 \
    ///       JKB_BASELAYERS=/abs/.firecracker/baselayers \
    ///       JKB_ROOTFS=/abs/.firecracker/base-rootfs-verity-cur.ext4 \
    ///       <test-bin> --ignored --nocapture db_vm_redeploy_during_hibernate_onbox
    ///
    /// Needs the runtime bridge `jkbr0` at 172.16.0.1/24 (created + removed here if absent) and
    /// `ebtables` (the TAP source-guard). `JKB_RACE_ROUNDS` (default 3) repeats the race.
    #[tokio::test]
    #[ignore = "on-box: needs KVM + root + baselayers + verity rootfs (JKB_ROOTFS)"]
    async fn db_vm_redeploy_during_hibernate_onbox() {
        let env = |k: &str| std::env::var(k).ok().map(PathBuf::from);
        let (Some(fc_data), Some(fc_release), Some(baselayers), Some(rootfs)) = (
            env("JKB_DATA"),
            env("JKB_FC_RELEASE"),
            env("JKB_BASELAYERS"),
            env("JKB_ROOTFS"),
        ) else {
            eprintln!("skip: set JKB_DATA, JKB_FC_RELEASE, JKB_BASELAYERS, JKB_ROOTFS");
            return;
        };
        let rounds: usize = std::env::var("JKB_RACE_ROUNDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        let kernel = if fc_data.join("vmlinux.bin").exists() {
            fc_data.join("vmlinux.bin")
        } else {
            fc_data.join("vmlinux-6.12.92.bin")
        };

        // Runtime bridge: setup_tap enslaves every TAP to jkbr0.
        let made_bridge = !std::process::Command::new("ip")
            .args(["link", "show", "jkbr0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        if made_bridge {
            run_cmd("ip", &["link", "add", "name", "jkbr0", "type", "bridge"])
                .await
                .unwrap();
            run_cmd("ip", &["addr", "add", "172.16.0.1/24", "dev", "jkbr0"])
                .await
                .unwrap();
            run_cmd("ip", &["link", "set", "jkbr0", "up"])
                .await
                .unwrap();
        }

        // A fresh data dir holding just what boot_db_vm reads: the BASE project's live tree (a
        // DbOnly image needs only `_database.json` + schema) and the shared baselayers store.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let data_dir = std::env::temp_dir().join(format!("jkbase-dbrace-{nanos}"));
        let pid = "dbrace";
        let db_id = vm_identity::vm_id(pid, vm_identity::VmRole::Db);
        let live = data_dir.join("hosting").join(pid).join("live");
        std::fs::create_dir_all(live.join("_database")).unwrap();
        std::fs::write(
            live.join("_database.json"),
            r#"{"engine":"rhypedb","schema":"schema.rhype","rules":null,"tier":"dedicated"}"#,
        )
        .unwrap();
        std::fs::write(
            live.join("_database/schema.rhype"),
            "type User {\n    name: String\n}\n",
        )
        .unwrap();
        for d in ["content-images", "run", "snapshots", "logs"] {
            std::fs::create_dir_all(data_dir.join(d)).unwrap();
        }
        std::os::unix::fs::symlink(&baselayers, data_dir.join("baselayers")).unwrap();

        let store = Store::open(&data_dir.join("control.redb")).unwrap();
        store
            .create_project(&jkbase_control::store::Project {
                id: pid.to_string(),
                name: pid.to_string(),
                tenant_id: None,
                current_version: Some(1),
                state: ProjectState::Active,
                vm_ip: None,
                domains: Vec::new(),
                generation: None,
                offsite_backup: false,
            })
            .unwrap();
        // Boot from a CAS-shaped rootfs path so a hibernate's snapshot is restore-viable on wake.
        let rootfs_hash = "a".repeat(64);
        let cas_dir = data_dir.join("base-rootfs");
        std::fs::create_dir_all(&cas_dir).unwrap();
        let cas_rootfs = rootfs_cas::blob_path(&cas_dir, &rootfs_hash);
        std::os::unix::fs::symlink(&rootfs, &cas_rootfs).unwrap();
        let host_id = "dbrace-host".to_string();
        let platform = Arc::new(Mutex::new(PlatformState {
            vms: HashMap::new(),
            vm_states: HashMap::new(),
            vm_incarnations: Incarnations::default(),
            vm_locks: Default::default(),
            fc_stopping: HashMap::new(),
            closing: false,
            vm_rootfs_hashes: HashMap::new(),
            wake_failures: HashMap::new(),
            store,
            firecracker_bin: fc_release.join("firecracker-v1.15.1-x86_64"),
            kernel_path: kernel,
            base_rootfs_path: cas_rootfs,
            base_rootfs_hash: rootfs_hash,
            data_dir: data_dir.clone(),
            data_disk: Arc::new(LocalLoop::open(data_dir.join("data-disks")).unwrap()),
            lease: Arc::new(FlockLease::open(data_dir.join("leases"), host_id.clone()).unwrap()),
            disk_tokens: HashMap::new(),
            host_id,
            is_leader: Arc::new(AtomicBool::new(true)),
            platform_egress: PlatformEgress::default(),
            layer_caches: None,
            served_deployments: Default::default(),
        }));
        let routing: jkbase_proxy::RoutingTable = Default::default();
        let domain_map: DomainMap = Default::default();
        let logs = data_dir.join("logs");
        let shipper = LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json"));
        let reach = jkbase_common::config::DbReachFacts {
            splice_secret: "dbrace-splice-secret-0123456789abcdef".to_string(),
            admin_token: "jkba_dbrace-admin-token-0123456789abcdef".to_string(),
            dedicated: false,
            jwks: None,
        };

        let fc_count = || {
            let out = std::process::Command::new("pgrep")
                .args(["-f", &vm_identity::fc_sock_pkill_pattern(&db_id)])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).lines().count()
        };
        let img = data_dir.join("data-disks").join(format!("{db_id}.img"));
        let loop_count = || {
            let out = std::process::Command::new("losetup")
                .args(["-j", img.to_str().unwrap()])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).lines().count()
        };

        // Run the body, then ALWAYS clean up (FCs, loops, TAP, bridge) before reporting.
        let outcome: std::result::Result<(), String> = async {
            boot_db_vm(pid, &live, &platform, Some(&reach))
                .await
                .map_err(|e| format!("initial boot_db_vm: {e:#}"))?;
            for round in 1..=rounds {
                // Hibernate the DB VM; redeploy as soon as hibernate has dropped the lock.
                let hib = tokio::spawn({
                    let (platform, routing, shipper) =
                        (platform.clone(), routing.clone(), shipper.clone());
                    let db_id = db_id.clone();
                    async move {
                        hibernate_if_free(&db_id, &platform, &routing, &shipper, None, None).await
                    }
                });
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                loop {
                    let st = platform.lock().await.vm_states.get(&db_id).copied();
                    if st == Some(VmLifecycle::Hibernating) {
                        break;
                    }
                    if std::time::Instant::now() > deadline {
                        return Err(format!("round {round}: never saw Hibernating ({st:?})"));
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let redeploy = boot_db_vm(pid, &live, &platform, Some(&reach)).await;
                let hib = hib.await.unwrap();
                eprintln!("[dbrace] round {round}: redeploy={redeploy:?} hibernate={hib:?}");
                redeploy.map_err(|e| format!("round {round}: redeploy failed: {e:#}"))?;
                // Let any straggling hibernate-side cleanup land before judging.
                tokio::time::sleep(Duration::from_millis(500)).await;

                let plat = platform.lock().await;
                let state = plat.vm_states.get(&db_id).copied();
                let has_vm = plat.vms.contains_key(&db_id);
                let token = plat.disk_tokens.get(&db_id).cloned();
                let snap = plat.store.get_snapshot_meta(&db_id).ok().flatten();
                let alloc = plat.store.get_vm_allocation(&db_id).unwrap().unwrap();
                let lease = plat.lease.clone();
                drop(plat);
                let lease_ok = match &token {
                    Some(t) => lease.renew(t, DISK_LEASE_TTL).await.is_ok(),
                    None => false,
                };
                let alive = agent_alive(&alloc.ip).await;
                let (fcs, loops) = (fc_count(), loop_count());
                eprintln!(
                    "[dbrace] round {round}: state={state:?} vm={has_vm} token={} lease_ok={lease_ok} \
                     snapshot_meta={} fcs={fcs} loops={loops} agent_alive={alive}",
                    token.is_some(),
                    snap.is_some()
                );
                if state != Some(VmLifecycle::Running)
                    || !has_vm
                    || !lease_ok
                    || snap.is_some()
                    || fcs != 1
                    || loops != 1
                    || !alive
                {
                    return Err(format!("round {round}: incoherent DB VM after the race"));
                }
            }

            // Then the DB VM must still hibernate + WAKE normally (the reach plane's path): a
            // settled hibernate leaves a snapshot, and `wake_project` on the `.db` id brings
            // it back Running — on main this aborted every DB-VM wake as "deleted".
            if !hibernate_if_free(&db_id, &platform, &routing, &shipper, None, None).await {
                return Err("final hibernate: busy".into());
            }
            {
                let plat = platform.lock().await;
                let st = plat.vm_states.get(&db_id).copied();
                let snap = plat.store.get_snapshot_meta(&db_id).ok().flatten();
                eprintln!("[dbrace] hibernated: state={st:?} snapshot_meta={}", snap.is_some());
                if st != Some(VmLifecycle::Hibernated) || snap.is_none() {
                    return Err("final hibernate did not settle Hibernated with a snapshot".into());
                }
            }
            for wake in 1..=2 {
                let ip = wake_project(
                    &db_id,
                    platform.clone(),
                    routing.clone(),
                    domain_map.clone(),
                    shipper.clone(),
                )
                .await
                .map_err(|e| format!("DB VM wake {wake}: {e:?}"))?;
                let plat = platform.lock().await;
                let state = plat.vm_states.get(&db_id).copied();
                let has_vm = plat.vms.contains_key(&db_id);
                let token = plat.disk_tokens.get(&db_id).cloned();
                let lease = plat.lease.clone();
                drop(plat);
                let lease_ok = match &token {
                    Some(t) => lease.renew(t, DISK_LEASE_TTL).await.is_ok(),
                    None => false,
                };
                let alive = agent_alive(&ip).await;
                let (fcs, loops) = (fc_count(), loop_count());
                eprintln!(
                    "[dbrace] wake {wake}: ip={ip} state={state:?} vm={has_vm} lease_ok={lease_ok} \
                     fcs={fcs} loops={loops} agent_alive={alive}"
                );
                if state != Some(VmLifecycle::Running)
                    || !has_vm
                    || !lease_ok
                    || fcs != 1
                    || loops != 1
                    || !alive
                {
                    return Err(format!("wake {wake}: incoherent DB VM"));
                }
                if wake == 1 {
                    hibernate_if_free(&db_id, &platform, &routing, &shipper, None, None).await;
                }
            }
            Ok(())
        }
        .await;

        // Cleanup: stop the VM, kill any straggler FC, detach the disk, drop TAP (+ bridge).
        {
            let mut plat = platform.lock().await;
            if let Some(mut vm) = plat.vms.remove(&db_id) {
                let _ = vm.stop().await;
            }
            reap_firecracker(&db_id).await.expect("reap the test DB VM");
            if let Some(t) = plat.disk_tokens.remove(&db_id) {
                let (dd, ls) = (plat.data_disk.clone(), plat.lease.clone());
                release_data_disk(&dd, &ls, &db_id, t).await;
            }
            let _ = plat.data_disk.detach(&db_id).await;
            if let Ok(Some(a)) = plat.store.get_vm_allocation(&db_id) {
                let _ = teardown_tap(&a.tap_device).await;
            }
        }
        if made_bridge {
            let _ = run_cmd("ip", &["link", "del", "jkbr0"]).await;
        }
        let _ = std::fs::remove_dir_all(&data_dir);

        outcome.unwrap();
        println!("PASS: {rounds} round(s) of DB-VM redeploy-during-hibernate left one coherent VM");
    }
}
