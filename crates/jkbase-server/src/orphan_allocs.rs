//! Boot-time reaping of orphaned VM allocations (IP + TAP + MAC slots).
//!
//! An allocation is the network identity a VM runs at. After a restart it is load-bearing in
//! exactly two cases, and orphaned in every other:
//!
//! 1. **A live VM** — a survivor re-adopted `Running` this start (adoption proved it alive), or
//!    one whose guest still answers on its IP (a VM we failed to adopt or reap: its IP must not be
//!    handed to another tenant while it can still speak from it).
//! 2. **A restorable snapshot** — a hibernated VM is deliberately NOT running, so no probe can
//!    see it, yet its guest RAM has this IP + MAC baked in and the Firecracker snapshot names this
//!    TAP. Dropping the allocation forces its next wake down the "no allocation" cold-boot path,
//!    which discards the snapshot (the 2026-12-10 incident: a plain `systemctl restart` cost all
//!    13 hibernated tenants their snapshots). The kept TAP needs nothing here: the wake's
//!    `setup_tap` recreates it if a reboot removed it and re-asserts isolation + the L2 guard.
//!
//! Keeping the record also keeps the slot reserved: `Store::allocate_vm` picks from the free slots
//! of the store's allocations, so a kept IP can never be handed to another project.
//!
//! Anything else carries no state the next wake needs (it cold-boots and allocates afresh), so
//! it is reaped to free the slot. A store read error keeps the allocation: reaping is the
//! irreversible side, and a kept slot costs one IP until the next start.

use crate::boot_reconcile::snapshot_on_disk;
use crate::platform::{PlatformState, VmLifecycle};
use crate::tap::{teardown_mail_slot, teardown_tap};
use crate::vm_identity;
use crate::vm_launch::Launcher;
use crate::vm_lock::VmGuard;
use anyhow::{Context, Result};
use jkbase_control::store::{Store, VmAllocation};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// What boot does with one allocation, before (or instead of) the liveness probe.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AllocVerdict {
    /// Load-bearing without a probe (adopted survivor, restorable snapshot, unreadable store).
    Keep(&'static str),
    /// Another host's VM: its IP lives on that host's network island, unreachable from here, so a
    /// probe would false-negative. Its liveness is that host's business (heartbeats), not ours.
    NotOurs,
    /// Kept only if its guest answers on `ip:80`; otherwise orphaned.
    Probe,
}

/// The probe-free part of the invariant (module docs). Pure over the store + data dir, so the
/// whole policy is unit-testable without a VM.
pub(crate) fn classify_allocation(
    alloc: &VmAllocation,
    me_host: &str,
    vm_states: &HashMap<String, VmLifecycle>,
    store: &Store,
    data_dir: &Path,
) -> AllocVerdict {
    // VM re-adoption §7: adoption already proved liveness via the agent HTTP probe; a
    // momentarily-slow guest could false-negative the 2s TCP probe and sever a live VM.
    if vm_states.get(&alloc.project_id) == Some(&VmLifecycle::Running) {
        return AllocVerdict::Keep("re-adopted survivor");
    }
    // Empty host_id = single-node / pre-placement = local.
    if !alloc.host_id.is_empty() && alloc.host_id != me_host {
        return AllocVerdict::NotOurs;
    }
    // A DB VM (`{base}.db`) has no project row of its own: it belongs to its base project.
    let owner = vm_identity::base_project_id(&alloc.project_id);
    let registered = match store.get_project(owner) {
        Ok(p) => p.is_some(),
        Err(_) => return AllocVerdict::Keep("store unreadable"),
    };
    if !registered {
        // Deleted (or never-registered) owner: nothing will wake it. Still probed, so a leaked
        // guest that answers keeps its IP out of the free pool until it is gone.
        return AllocVerdict::Probe;
    }
    match vm_identity::split_vm_id(&alloc.project_id).1 {
        vm_identity::VmRole::App | vm_identity::VmRole::Db => {}
        // No deploy would ever give it another slot.
        vm_identity::VmRole::Mail => return AllocVerdict::Keep("a mail VM's"),
    }
    match snapshot_on_disk(data_dir, store, &alloc.project_id) {
        Ok(true) => AllocVerdict::Keep("hibernated with a restorable snapshot"),
        Ok(false) => AllocVerdict::Probe,
        Err(_) => AllocVerdict::Keep("store unreadable"),
    }
}

/// Reap every orphaned allocation (module docs). Runs once at boot, after re-adoption and before
/// the reconcilers and the proxy.
pub(crate) async fn cleanup_orphans(platform: &Arc<Mutex<PlatformState>>) {
    let plat = platform.lock().await;
    let allocs = match plat.store.list_vm_allocations() {
        Ok(a) => a,
        Err(e) => {
            warn!(error = %e, "listing VM allocations failed; no orphan cleanup this start");
            return;
        }
    };

    for alloc in &allocs {
        match classify_allocation(
            alloc,
            &plat.host_id,
            &plat.vm_states,
            &plat.store,
            &plat.data_dir,
        ) {
            AllocVerdict::Keep(why) => {
                info!(project = %alloc.project_id, ip = %alloc.ip, reason = why, "keeping VM allocation");
                continue;
            }
            AllocVerdict::NotOurs => continue,
            AllocVerdict::Probe => {}
        }
        let reachable = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(format!("{}:80", alloc.ip)),
        )
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false);

        if !reachable {
            info!(
                project = %alloc.project_id,
                ip = %alloc.ip,
                "cleaning up orphaned allocation"
            );
            // Free the address only once its guest is dead and cut off the bridge: that it doesn't
            // answer :80 proves neither, and the next holder's identity
            // (mail attestation, `jkbase_control::mail::attest`) counts on no frame from this
            // guest arriving after the slot is handed out. A Firecracker or TAP that won't go
            // keeps the slot for the next start.
            if let Err(e) = free_orphan(&plat, alloc).await {
                warn!(project = %alloc.project_id, tap = %alloc.tap_device, error = %e,
                      "orphaned allocation's VM or TAP won't go; keeping its slot");
            }
        }
    }
}

/// Give up the slot of `alloc` under the VM's lock, if nothing of its VM is left.
async fn free_orphan(plat: &PlatformState, alloc: &VmAllocation) -> Result<()> {
    let id = &alloc.project_id;
    let _vm = gone(plat, id).await?;
    match vm_identity::split_vm_id(id).1 {
        vm_identity::VmRole::App | vm_identity::VmRole::Db => {
            teardown_tap(&alloc.tap_device).await?
        }
        vm_identity::VmRole::Mail => teardown_mail_slot(&alloc.tap_device).await?,
    }
    plat.store.remove_vm_allocation(id)?;
    Ok(())
}

/// The lock of the VM `id`, if nothing of it is left. Re-adoption has begun to reap each, and has its
/// lock till that is settled. Here only an end that comes at once is waited for, as the platform's lock
/// is held.
async fn gone(plat: &PlatformState, id: &str) -> Result<VmGuard> {
    let vm = plat.vm_locks.try_lock(id);
    let vm = vm.context("it is still being reaped")?;
    let launcher = Launcher::of(plat);
    launcher.jail_is_clear(id)?;
    let reaped = tokio::time::timeout(Duration::from_secs(1), launcher.reap(id)).await;
    let reaped = reaped.context("it is slow to die")?;
    reaped.map_err(|e| anyhow::anyhow!("firecracker: {e}"))?;
    Ok(vm)
}

#[cfg(test)]
#[path = "orphan_allocs_onbox.rs"]
mod onbox;

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::{Project, ProjectState, SnapshotMeta};

    struct Fx {
        _root: tempfile::TempDir,
        data: std::path::PathBuf,
        store: Store,
    }

    fn fx() -> Fx {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir_all(data.join("content-images")).unwrap();
        let store = Store::open(&root.path().join("s.redb")).unwrap();
        Fx {
            _root: root,
            data,
            store,
        }
    }

    /// Its reaper may be at it for half a minute; the lock isn't held for that, nor the slot freed.
    #[tokio::test(start_paused = true)]
    async fn an_orphan_that_hangs_holds_up_no_start() {
        for (id, leaf) in HELD {
            let f = fx();
            let mut slot = alloc(id, "");
            slot.ip = "127.0.0.9".into(); // nobody listens there
            f.store.save_vm_allocation(&slot).unwrap();
            std::fs::create_dir_all(f.data.join(leaf)).unwrap();
            let plat = PlatformState::for_test(&f.data, f.store.clone());
            let begun = tokio::time::Instant::now();
            cleanup_orphans(&Arc::new(Mutex::new(plat))).await;
            assert!(begun.elapsed() < Duration::from_secs(5), "{id}");
            assert!(f.store.get_vm_allocation(id).unwrap().is_some(), "{id}");
        }
    }

    /// A VM of each role, and what in the tests' cgroup tree makes its jail one that won't go.
    const HELD: [(&str, &str); 3] = [
        ("gone", "cgroup/jkbase-app/gone/held"),
        ("gone.db", "cgroup/jkbase-db/gone/held"),
        ("gone.mail", "cgroup/jkbase-mail/gone/held"),
    ];

    /// Its jail may be gone, but whoever ends it isn't done: the slot is theirs to use till then.
    #[tokio::test]
    async fn a_busy_vms_slot_isnt_freed_under_it() {
        for (id, leaf) in HELD {
            let f = fx();
            let plat = PlatformState::for_test(&f.data, f.store.clone());
            let ending = plat.vm_locks.try_lock(id).unwrap();
            assert!(gone(&plat, id).await.is_err());
            drop(ending);
            let held = gone(&plat, id).await.unwrap();
            assert!(plat.vm_locks.try_lock(id).is_none(), "till it is freed");
            drop(held);
            std::fs::create_dir_all(f.data.join(leaf)).unwrap();
            assert!(gone(&plat, id).await.is_err());
        }
    }

    /// Whoever has the VM may be using its slot.
    #[tokio::test]
    async fn a_busy_orphans_slot_isnt_freed_under_it() {
        for id in ["orphan-busy", "orphan-busy.db"] {
            let f = fx();
            let mut slot = alloc(id, "");
            slot.ip = "127.0.0.9".into(); // nobody listens there
            slot.tap_device = "jkbor8".into();
            f.store.save_vm_allocation(&slot).unwrap();
            let plat = PlatformState::for_test(&f.data, f.store.clone());
            let held = plat.vm_locks.try_lock(id).unwrap();
            let plat = Arc::new(Mutex::new(plat));
            cleanup_orphans(&plat).await;
            assert!(f.store.get_vm_allocation(id).unwrap().is_some());
            drop(held);
            cleanup_orphans(&plat).await;
            assert!(f.store.get_vm_allocation(id).unwrap().is_none());
        }
    }

    /// Nothing answers for it, but its process is there: it ends before the slot is let go.
    #[tokio::test]
    async fn an_orphans_silent_firecracker_dies_before_its_slot_goes() {
        let f = fx();
        let mut slot = alloc("orphan-reap-test", "");
        slot.ip = "127.0.0.9".into(); // nobody listens there
        slot.tap_device = "jkbor9".into();
        f.store.save_vm_allocation(&slot).unwrap();
        let sock = f.data.join("run/orphan-reap-test/firecracker.sock");
        let name = format!("vmm --api-sock {}", sock.display());
        let mut vmm = tokio::process::Command::new("bash")
            .args(["-c", "exec -a \"$0\" sleep 60", &name])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let plat = PlatformState::for_test(&f.data, f.store.clone());
        cleanup_orphans(&Arc::new(Mutex::new(plat))).await;
        assert!(f.store.list_vm_allocations().unwrap().is_empty());
        let ended = tokio::time::timeout(Duration::from_secs(1), vmm.wait()).await;
        assert!(ended.is_ok(), "it still runs");
    }

    fn alloc(id: &str, host: &str) -> VmAllocation {
        VmAllocation {
            project_id: id.into(),
            ip: "172.16.0.9".into(),
            tap_device: "tap9".into(),
            mac: "06:00:ac:10:00:09".into(),
            host_id: host.into(),
            placement_epoch: 0,
            held_since: None,
        }
    }

    fn register(f: &Fx, id: &str, state: ProjectState) {
        f.store
            .create_project(&Project {
                id: id.into(),
                name: id.into(),
                tenant_id: None,
                current_version: Some(1),
                state,
                vm_ip: None,
                domains: Vec::new(),
                generation: None,
            })
            .unwrap();
    }

    /// A snapshot as hibernate leaves it: record + both files + the metadata image under it.
    /// `files` false = the record survives but its files are gone (unrestorable).
    fn snapshot(f: &Fx, vm_id: &str, files: bool) {
        std::fs::write(
            f.data.join("content-images").join(format!("{vm_id}.ext4")),
            b"x",
        )
        .unwrap();
        let dir = f.data.join("snapshots").join(vm_id).join("s1");
        std::fs::create_dir_all(&dir).unwrap();
        if files {
            std::fs::write(dir.join("snapshot"), b"s").unwrap();
            std::fs::write(dir.join("mem"), b"m").unwrap();
        }
        f.store
            .save_snapshot_meta(&SnapshotMeta {
                project_id: vm_id.into(),
                snapshot_path: dir.join("snapshot").to_string_lossy().into_owned(),
                mem_file_path: dir.join("mem").to_string_lossy().into_owned(),
                created_at: 0,
                vcpu_count: 1,
                mem_size_mib: 1024,
                base_rootfs_hash: None,
                rootfs_hash_v2: None,
                deployment_version: Some(1),
                unconfirmed: false,
            })
            .unwrap();
    }

    fn verdict(f: &Fx, a: &VmAllocation, states: &HashMap<String, VmLifecycle>) -> AllocVerdict {
        classify_allocation(a, "me", states, &f.store, &f.data)
    }

    /// The incident: a hibernated project (VM deliberately not running, so unreachable) keeps
    /// its allocation across a restart — whatever its persisted state says (a crash between the
    /// snapshot publish and the Hibernated write leaves it Active) and on either host-id form.
    #[test]
    fn hibernated_with_restorable_snapshot_is_kept() {
        let f = fx();
        let none = HashMap::new();
        for (id, state) in [
            ("hib", ProjectState::Hibernated),
            ("act", ProjectState::Active),
        ] {
            register(&f, id, state);
            snapshot(&f, id, true);
            for host in ["", "me"] {
                assert!(
                    matches!(verdict(&f, &alloc(id, host), &none), AllocVerdict::Keep(_)),
                    "{id} on host {host:?}"
                );
            }
        }
    }

    /// A dedicated DB VM's snapshot is keyed by its rendered id and owned by its base project.
    #[test]
    fn dedicated_db_vm_snapshot_is_kept_via_its_base_project() {
        let f = fx();
        register(&f, "shop", ProjectState::Hibernated);
        let db = vm_identity::vm_id("shop", vm_identity::VmRole::Db);
        snapshot(&f, &db, true);
        assert!(matches!(
            verdict(&f, &alloc(&db, ""), &HashMap::new()),
            AllocVerdict::Keep(_)
        ));
    }

    /// A mail VM that is down keeps its slot while its project exists, with or without a snapshot;
    /// once the project is gone it is looked at like any other.
    #[test]
    fn a_mail_vms_slot_is_kept_while_its_project_exists() {
        let f = fx();
        let none = HashMap::new();
        let mail = alloc("shop.mail", "");
        assert_eq!(verdict(&f, &mail, &none), AllocVerdict::Probe);
        register(&f, "shop", ProjectState::Active);
        assert!(matches!(verdict(&f, &mail, &none), AllocVerdict::Keep(_)));
    }

    /// Genuine orphans still go to the probe (and so are reaped when nothing answers): no
    /// snapshot; a snapshot record whose files are gone; a snapshot without its metadata image;
    /// a snapshot whose owning project was deleted.
    #[test]
    fn genuine_orphans_are_probed() {
        let f = fx();
        let none = HashMap::new();

        register(&f, "cold", ProjectState::Active); // died unadopted: no snapshot
        assert_eq!(verdict(&f, &alloc("cold", ""), &none), AllocVerdict::Probe);

        register(&f, "gone-files", ProjectState::Hibernated);
        snapshot(&f, "gone-files", false);
        assert_eq!(
            verdict(&f, &alloc("gone-files", ""), &none),
            AllocVerdict::Probe
        );

        register(&f, "no-image", ProjectState::Hibernated);
        snapshot(&f, "no-image", true);
        std::fs::remove_file(f.data.join("content-images").join("no-image.ext4")).unwrap();
        assert_eq!(
            verdict(&f, &alloc("no-image", ""), &none),
            AllocVerdict::Probe
        );

        snapshot(&f, "deleted", true); // snapshot left behind, project row gone
        assert_eq!(
            verdict(&f, &alloc("deleted", ""), &none),
            AllocVerdict::Probe
        );
        let orphan_db = vm_identity::vm_id("deleted", vm_identity::VmRole::Db);
        snapshot(&f, &orphan_db, true);
        assert_eq!(
            verdict(&f, &alloc(&orphan_db, ""), &none),
            AllocVerdict::Probe
        );
    }

    /// Re-adopted survivors are kept without a probe; a peer host's allocations are never ours
    /// to judge, even one with a snapshot record here.
    #[test]
    fn survivors_kept_and_peers_skipped() {
        let f = fx();
        register(&f, "live", ProjectState::Active);
        let states = HashMap::from([("live".to_string(), VmLifecycle::Running)]);
        assert!(matches!(
            verdict(&f, &alloc("live", ""), &states),
            AllocVerdict::Keep(_)
        ));

        register(&f, "peer", ProjectState::Hibernated);
        snapshot(&f, "peer", true);
        assert_eq!(
            verdict(&f, &alloc("peer", "other"), &HashMap::new()),
            AllocVerdict::NotOurs
        );
    }
}
