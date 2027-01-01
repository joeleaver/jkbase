//! On-box, real Firecracker: a hibernated VM survives a server restart as a SNAPSHOT RESTORE, not
//! a cold boot (the 2026-12-10 incident). Boots a VM, hibernates it, then "restarts" exactly as a
//! new process does — fresh in-memory state over the same store + data dir, the boot cleanup and
//! domain backfill — with the TAP deleted as a host reboot would, and wakes it.
//!
//!   cargo test -p jkbase-server --no-run
//!   sudo env JKB_DATA=/abs/.firecracker JKB_FC_RELEASE=/abs/.firecracker/release-v1.15.1-x86_64 \
//!       JKB_BASELAYERS=/abs/.firecracker/baselayers \
//!       JKB_ROOTFS=/abs/.firecracker/base-rootfs-verity-cur.ext4 \
//!       <test-bin> --ignored --nocapture hibernated_vm_restores_after_restart_onbox
//!
//! Needs the runtime bridge `jkbr0` at 172.16.0.1/24 (created + removed here if absent). It runs
//! the boot cleanup in-process rather than starting a jkbase-server, whose boot reapers are
//! host-wide and would kill other on-box tests' VMs.

use crate::boot_reconcile::backfill_domains;
use crate::data_disk::release_data_disk;
use crate::db_vm::boot_db_vm;
use crate::hibernate::{Why, hibernate_if_free};
use crate::log_shipper::LogShipper;
use crate::orphan_allocs::cleanup_orphans;
use crate::platform::{Incarnations, PlatformState, VmLifecycle};
use crate::rootfs_cas;
use crate::tap::{run_cmd, teardown_tap};
use crate::vm_identity;
use crate::vm_launch::Launcher;
use crate::wake::wake_project;
use jkbase_common::config::PlatformEgress;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store, VmAllocation};
use jkbase_proxy::DomainMap;
use jkbase_substrate::{FlockLease, LocalLoop};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;

/// Tees the tracing output to stderr and a buffer, so the test can read the wake's outcome.
#[derive(Clone)]
struct Tee(Arc<StdMutex<Vec<u8>>>);
impl Write for Tee {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        std::io::stderr().write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Env {
    fc_release: PathBuf,
    kernel: PathBuf,
    cas_rootfs: PathBuf,
    rootfs_hash: String,
    data_dir: PathBuf,
}

/// A fresh process's platform state over `store` (nothing in memory: no VMs, no lifecycle).
fn platform(env: &Env, store: Store) -> Arc<Mutex<PlatformState>> {
    let host_id = "restart-host".to_string();
    Arc::new(Mutex::new(PlatformState {
        vms: HashMap::new(),
        vm_states: HashMap::new(),
        vm_incarnations: Incarnations::default(),
        vm_locks: Default::default(),
        mail_steps: Default::default(),
        own_traffic: Default::default(),
        earlier_launch: false,
        earlier_since: Some(0),
        fc_stopping: HashMap::new(),
        closing: false,
        sleeps: Default::default(),
        flush_tries: Default::default(),
        deploying: Default::default(),
        vm_ends: Default::default(),
        vm_rootfs_hashes: HashMap::new(),
        wake_failures: HashMap::new(),
        store,
        firecracker_bin: env.fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: env.kernel.clone(),
        base_rootfs_path: env.cas_rootfs.clone(),
        base_rootfs_hash: env.rootfs_hash.clone(),
        data_dir: env.data_dir.clone(),
        data_disk: Arc::new(LocalLoop::open(env.data_dir.join("data-disks")).unwrap()),
        lease: Arc::new(FlockLease::open(env.data_dir.join("leases"), host_id.clone()).unwrap()),
        disk_tokens: HashMap::new(),
        host_id,
        is_leader: Arc::new(AtomicBool::new(true)),
        platform_egress: PlatformEgress::default(),
        layer_caches: None,
        served_deployments: Default::default(),
        disk_checks: crate::disk_health::Shared::new(&env.data_dir, &env.data_dir),
    }))
}

fn tap_exists(tap: &str) -> bool {
    std::process::Command::new("ip")
        .args(["link", "show", tap])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[tokio::test]
#[ignore = "on-box: needs KVM + root + baselayers + verity rootfs (JKB_ROOTFS)"]
async fn hibernated_vm_restores_after_restart_onbox() {
    let var = |k: &str| std::env::var(k).ok().map(PathBuf::from);
    let (Some(fc_data), Some(fc_release), Some(baselayers), Some(rootfs)) = (
        var("JKB_DATA"),
        var("JKB_FC_RELEASE"),
        var("JKB_BASELAYERS"),
        var("JKB_ROOTFS"),
    ) else {
        eprintln!("skip: set JKB_DATA, JKB_FC_RELEASE, JKB_BASELAYERS, JKB_ROOTFS");
        return;
    };
    let logs = Arc::new(StdMutex::new(Vec::new()));
    let tee = Tee(logs.clone());
    let _trace = jkbase_test_log::capture(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || tee.clone())
            .finish(),
    );
    let kernel = if fc_data.join("vmlinux.bin").exists() {
        fc_data.join("vmlinux.bin")
    } else {
        fc_data.join("vmlinux-6.12.92.bin")
    };
    let made_bridge = !tap_exists("jkbr0");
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

    // The VM: a dedicated DB VM, which boots from a `_database.json` alone (no app build).
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let data_dir = std::env::temp_dir().join(format!("jkbase-restart-{nanos}"));
    let pid = "restartkeep";
    let vm = vm_identity::vm_id(pid, vm_identity::VmRole::Db);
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
    let rootfs_hash = "b".repeat(64);
    let cas_dir = data_dir.join("base-rootfs");
    std::fs::create_dir_all(&cas_dir).unwrap();
    let cas_rootfs = rootfs_cas::blob_path(&cas_dir, &rootfs_hash);
    std::os::unix::fs::symlink(&rootfs, &cas_rootfs).unwrap();
    let env = Env {
        fc_release,
        kernel,
        cas_rootfs,
        rootfs_hash,
        data_dir: data_dir.clone(),
    };

    let store_path = data_dir.join("control.redb");
    let store = Store::open(&store_path).unwrap();
    store
        .create_project(&Project {
            id: pid.to_string(),
            name: pid.to_string(),
            tenant_id: None,
            current_version: Some(1),
            state: ProjectState::Active,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
        })
        .unwrap();
    let routing: jkbase_proxy::RoutingTable = Default::default();
    let domain_map: DomainMap = Default::default();
    let shipper = LogShipper::new(
        LogStore::new(data_dir.join("logs")),
        data_dir.join("logs").join(".cursors.json"),
    );
    let reach = jkbase_common::config::DbReachFacts {
        splice_secret: "restart-splice-secret-0123456789abcdef".to_string(),
        admin_token: "jkba_restart-admin-token-0123456789abcdef".to_string(),
        dedicated: false,
        jwks: None,
    };

    let mut slot = Some(platform(&env, store));
    let outcome: Result<(), String> = async {
        let plat_now = slot.clone().unwrap();
        // 1. Boot + hibernate (the shutdown pass's per-VM step).
        boot_db_vm(pid, &live, &plat_now, Some(&reach)).await.map_err(|e| format!("boot: {e:#}"))?;
        if !hibernate_if_free(&vm, &plat_now, &routing, &shipper, Why::MustStop).await {
            return Err("hibernate: busy".into());
        }
        let alloc = {
            let p = plat_now.lock().await;
            if p.vm_states.get(&vm) != Some(&VmLifecycle::Hibernated) {
                return Err("did not settle Hibernated".into());
            }
            p.store.get_snapshot_meta(&vm).unwrap().ok_or("no snapshot after hibernate")?;
            p.store.get_vm_allocation(&vm).unwrap().ok_or("no allocation after hibernate")?
        };

        // 2. The process goes away (nothing running to drop: the VM is hibernated). A ghost
        //    allocation — no project, nothing answering — stands in for a genuine orphan.
        drop(plat_now);
        let Ok(old) = Arc::try_unwrap(slot.take().unwrap()) else {
            return Err("platform still shared".into());
        };
        let store = old.into_inner().store;
        let ghost = VmAllocation {
            project_id: "ghost".into(),
            ip: "172.16.0.250".into(),
            tap_device: "tap250".into(),
            mac: "06:00:ac:10:00:fa".into(),
            host_id: String::new(),
            placement_epoch: 0,
            held_since: None,
        };
        store.save_vm_allocation(&ghost).unwrap();
        drop(store);
        // A host reboot also loses the TAP; the wake must recreate it.
        teardown_tap(&alloc.tap_device).await.map_err(|e| format!("drop tap: {e:#}"))?;

        // 3. The new process: fresh state over the same store + data dir, then the boot steps
        //    the restart runs before serving (main.rs).
        let plat_now = platform(&env, Store::open(&store_path).unwrap());
        slot = Some(plat_now.clone());
        cleanup_orphans(&plat_now).await;
        backfill_domains(&plat_now, &domain_map).await;
        {
            let p = plat_now.lock().await;
            let kept = p.store.get_vm_allocation(&vm).unwrap();
            let ghost_left = p.store.get_vm_allocation("ghost").unwrap();
            eprintln!(
                "[restart] after boot cleanup: {vm} allocation kept={} (ip {}), ghost reaped={}, state={:?}",
                kept.is_some(),
                alloc.ip,
                ghost_left.is_none(),
                p.vm_states.get(&vm)
            );
            if kept.map(|a| a.ip) != Some(alloc.ip.clone()) {
                return Err("hibernated VM's allocation was reaped by the restart".into());
            }
            if ghost_left.is_some() {
                return Err("genuine orphan allocation was not reaped".into());
            }
            // backfill registers the BASE project Hibernated; a DB VM has no state of its own
            // until woken, and a stateless wake takes the same allocation path as a Hibernated one.
            if p.vm_states.get(pid) != Some(&VmLifecycle::Hibernated)
                || p.vm_states.contains_key(&vm)
            {
                return Err("unexpected lifecycle state after the restart".into());
            }
        }
        if tap_exists(&alloc.tap_device) {
            return Err("TAP should be gone before the wake (simulated reboot)".into());
        }

        // 4. Wake: restore, not "no allocation, cold booting".
        logs.lock().unwrap().clear();
        let ip = wake_project(
            &vm,
            plat_now.clone(),
            routing.clone(),
            domain_map.clone(),
            shipper.clone(),
        )
        .await
        .map_err(|e| format!("wake: {e:?}"))?;
        let log = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
        let restored = log.contains("restoring from snapshot")
            && (log.contains("wake_outcome=\"restored\"") || log.contains("wake_outcome=restored"));
        let cold = log.contains("no allocation, cold booting");
        let alive = crate::agent_client::agent_alive(&ip).await;
        eprintln!(
            "[restart] wake: ip={ip} restored={restored} no_alloc_cold_boot={cold} \
             tap_recreated={} agent_alive={alive}",
            tap_exists(&alloc.tap_device)
        );
        if !restored || cold || ip != alloc.ip || !alive {
            return Err("wake after restart did not restore from the snapshot".into());
        }
        Ok(())
    }
    .await;

    if let Some(p) = &slot {
        cleanup(p, &vm).await;
    }
    if made_bridge {
        let _ = run_cmd("ip", &["link", "del", "jkbr0"]).await;
    }
    let _ = std::fs::remove_dir_all(&data_dir);
    outcome.unwrap();
    println!("PASS: a hibernated VM restored from its snapshot across a restart");
}

async fn cleanup(platform: &Arc<Mutex<PlatformState>>, vm: &str) {
    let mut plat = platform.lock().await;
    if let Some(mut v) = plat.vms.remove(vm) {
        let _ = v.stop().await;
    }
    let _ = Launcher::of(&plat).reap(vm).await;
    if let Some(t) = plat.disk_tokens.remove(vm) {
        let (dd, ls) = (plat.data_disk.clone(), plat.lease.clone());
        release_data_disk(&dd, &ls, vm, t).await;
    }
    let _ = plat.data_disk.detach(vm).await;
    if let Ok(Some(a)) = plat.store.get_vm_allocation(vm) {
        let _ = teardown_tap(&a.tap_device).await;
    }
}
