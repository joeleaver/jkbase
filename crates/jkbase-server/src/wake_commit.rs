//! The end of a wake: the checks that decide whether a booted VM may be committed to Running, and
//! [`abort_wake`], which throws one away when it may not.

use crate::data_disk::DiskLeaseGuard;
use crate::handoff;
use crate::platform::PlatformState;
use crate::snapshot_invalidate::drop_snapshot_record;
use anyhow::Result;
use jkbase_control::store::{ProjectState, Store};
use jkbase_orch::vm::VmInstance;
use std::path::Path;

/// Whether the base project is still the incarnation the wake started for (`wake_generation`,
/// read when the wake was elected). A delete, a delete + re-register (possibly by another
/// tenant) or a store error all answer `false`: the wake must abort, never commit a VM built
/// for one incarnation under another's row.
pub(crate) fn still_this_incarnation(
    store: &Store,
    base_pid: &str,
    wake_generation: Option<&str>,
) -> bool {
    matches!(store.project_generation(base_pid), Ok(Some(g)) if Some(g.as_str()) == wake_generation)
}

/// Mark the project Active, as a compare-and-swap on `wake_generation` rather than on the
/// generation of the row read here: the write is refused ([`ProjectWriteConflict`]) when the row
/// is no longer the incarnation the wake started for, however early in the wake it changed. A
/// DB VM (`{id}.db`) has no row of its own (nothing to write; its base row was checked by
/// [`still_this_incarnation`]); an app VM's row was checked under the same platform lock.
///
/// [`ProjectWriteConflict`]: jkbase_control::store::ProjectWriteConflict
pub(crate) fn persist_active(
    store: &Store,
    project_id: &str,
    wake_generation: Option<String>,
) -> Result<()> {
    match store.get_project(project_id)? {
        Some(mut proj) => {
            proj.state = ProjectState::Active;
            proj.generation = wake_generation;
            store.update_project(&proj)
        }
        None => Ok(()),
    }
}

/// Abandon a booted-but-uncommitted wake: the project was deleted (or replaced) under it, its
/// data-disk writer couldn't be recorded, or its state couldn't be persisted. Clear the wake's
/// lifecycle state and throttle like any failed wake (so traffic at a deleted project can't drive
/// serial boots), then SIGKILL the FC FIRST and release the guard AWAITED — not via the
/// fire-and-forget Drop backstop, whose deferred detach could later `losetup -d` a recreated
/// same-slug VM's live device. The platform lock is dropped first so the release's losetup I/O
/// isn't held under the mutex. No handoff was written this wake (that happens at commit), but a
/// stale one from a prior incarnation must not survive a delete-during-wake, so it is removed
/// defensively.
///
/// The hibernation snapshot is INVALIDATED (record, then files — see
/// [`crate::snapshot_invalidate`]), whatever the boot's outcome: the guest being thrown away has
/// run on the data disk, so the snapshot's RAM no longer matches it. Left in place, the next
/// wake would pass the restore decision again and resume that RAM onto the changed disk —
/// filesystem/DB corruption. That holds for a cold boot after a FAILED restore too (the snapshot
/// still looks viable), so it is not limited to a `restored` outcome; costing one cold boot when
/// it wasn't needed is the safe side.
pub(crate) async fn abort_wake(
    mut plat: tokio::sync::MutexGuard<'_, PlatformState>,
    project_id: &str,
    mut vm: VmInstance,
    disk_guard: Option<DiskLeaseGuard>,
    runtime_dir: &Path,
    snapshot_dir: &Path,
) {
    plat.vm_states.remove(project_id);
    plat.vm_rootfs_hashes.remove(project_id);
    plat.wake_failures
        .insert(project_id.to_string(), std::time::Instant::now());
    let stale = drop_snapshot_record(&plat.store, project_id, snapshot_dir);
    drop(plat);
    let _ = vm.stop().await; // synchronous-to-death before detaching the disk it maps
    if let Some(g) = disk_guard {
        g.release().await; // detach + lease release inline; disarms so Drop no-ops
    }
    stale.remove_files().await;
    handoff::remove(runtime_dir, project_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adoption::{proc_alive_at, proc_starttime};
    use crate::platform::{Incarnations, VmLifecycle};
    use crate::rootfs_cas;
    use crate::wake::snapshot_restore_decision;
    use jkbase_common::config::PlatformEgress;
    use jkbase_control::store::{Project, SnapshotMeta, is_project_write_conflict};
    use jkbase_substrate::{FlockLease, LocalLoop};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Mutex;

    fn project(id: &str) -> Project {
        Project {
            id: id.to_string(),
            name: id.to_string(),
            tenant_id: None,
            current_version: Some(3),
            state: ProjectState::Hibernated,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
        }
    }

    fn platform(data_dir: &Path, store: Store) -> PlatformState {
        let host_id = "abort-host".to_string();
        PlatformState {
            vms: HashMap::new(),
            vm_states: HashMap::new(),
            vm_incarnations: Incarnations::default(),
            db_boots: HashMap::new(),
            vm_rootfs_hashes: HashMap::new(),
            wake_failures: HashMap::new(),
            store,
            firecracker_bin: PathBuf::from("/nonexistent/firecracker"),
            kernel_path: PathBuf::from("/nonexistent/vmlinux"),
            base_rootfs_path: PathBuf::from("/nonexistent/rootfs"),
            base_rootfs_hash: "c".repeat(64),
            data_dir: data_dir.to_path_buf(),
            data_disk: Arc::new(LocalLoop::open(data_dir.join("data-disks")).unwrap()),
            lease: Arc::new(FlockLease::open(data_dir.join("leases"), host_id.clone()).unwrap()),
            disk_tokens: HashMap::new(),
            host_id,
            is_leader: Arc::new(AtomicBool::new(true)),
            platform_egress: PlatformEgress::default(),
        }
    }

    /// A wake that RESTORED the guest and then failed to commit (the Active write or
    /// `set_writer_pid` failed, or the project was deleted) is thrown away by `abort_wake`. The
    /// restored guest may have written its data disk, so the snapshot must be gone: the next
    /// wake's decision is a cold boot, never a resume of the old RAM onto the newer disk.
    #[tokio::test]
    async fn abort_after_restore_invalidates_the_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path();
        let cas = data.join("base-rootfs");
        std::fs::create_dir_all(&cas).unwrap();
        let hash = "b".repeat(64);
        std::fs::write(rootfs_cas::blob_path(&cas, &hash), b"rootfs").unwrap();
        let snapshot_dir = data.join("snapshots").join("p");
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        let (snap, mem) = (snapshot_dir.join("snapshot"), snapshot_dir.join("mem"));
        std::fs::write(&snap, b"s").unwrap();
        std::fs::write(&mem, b"m").unwrap();
        let store = Store::open(&data.join("db.redb")).unwrap();
        store.create_project(&project("p")).unwrap();
        store
            .save_snapshot_meta(&SnapshotMeta {
                project_id: "p".into(),
                snapshot_path: snap.to_string_lossy().into_owned(),
                mem_file_path: mem.to_string_lossy().into_owned(),
                created_at: 0,
                vcpu_count: 1,
                mem_size_mib: 1024,
                base_rootfs_hash: Some(hash.clone()),
                deployment_version: Some(3),
            })
            .unwrap();
        let (restore_hash, outcome) = snapshot_restore_decision(
            store.get_snapshot_meta("p").unwrap().as_ref(),
            Some(3),
            &cas,
        );
        assert_eq!(
            (restore_hash.as_deref(), outcome),
            (Some(hash.as_str()), "restored")
        );

        // The "restored VM": a real process standing in for its Firecracker, adopted by pid so
        // `stop()` SIGKILLs it and confirms its death. A waiter thread reaps it, so the pid
        // doesn't linger as a zombie that `proc_alive_at` would still count as alive.
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id();
        let starttime = proc_starttime(pid).unwrap();
        let reaper = std::thread::spawn(move || child.wait());
        let runtime_dir = data.join("run");
        let vm = VmInstance::adopt("p", &runtime_dir, pid, starttime, None);

        let platform = Mutex::new(platform(data, store));
        let mut plat = platform.lock().await;
        plat.vm_states.insert("p".into(), VmLifecycle::Waking);
        abort_wake(plat, "p", vm, None, &runtime_dir, &snapshot_dir).await;

        reaper.join().unwrap().unwrap();
        assert!(!proc_alive_at(pid, starttime), "the VM must be stopped");
        let plat = platform.lock().await;
        let meta = plat.store.get_snapshot_meta("p").unwrap();
        assert!(meta.is_none(), "the snapshot record must be removed");
        assert!(!snapshot_dir.exists(), "the snapshot files must be removed");
        assert_eq!(
            snapshot_restore_decision(meta.as_ref(), Some(3), &cas),
            (None, "coldboot_fresh"),
            "the next wake must cold-boot"
        );
        assert!(!plat.vm_states.contains_key("p"));
        assert!(
            plat.wake_failures.contains_key("p"),
            "an aborted wake is throttled"
        );
    }

    /// The commit CAS is on the generation captured when the wake STARTED: a delete +
    /// re-register of the slug at any point during the wake refuses the Active write and fails
    /// the incarnation check, even though the row read at commit time is self-consistent.
    #[test]
    fn a_reregister_during_the_wake_refuses_the_commit() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join("db.redb")).unwrap();
        store.create_project(&project("p")).unwrap();
        let wake_generation = store.project_generation("p").unwrap();
        assert!(wake_generation.is_some());

        store.delete_project("p").unwrap();
        store.create_project(&project("p")).unwrap();

        assert!(!still_this_incarnation(
            &store,
            "p",
            wake_generation.as_deref()
        ));
        let e = persist_active(&store, "p", wake_generation).unwrap_err();
        assert!(is_project_write_conflict(&e), "{e}");
        let row = store.get_project("p").unwrap().unwrap();
        assert_eq!(
            row.state,
            ProjectState::Hibernated,
            "the new incarnation is untouched"
        );
    }

    /// The same incarnation commits: the check passes and the row becomes Active.
    #[test]
    fn the_same_incarnation_commits() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join("db.redb")).unwrap();
        store.create_project(&project("p")).unwrap();
        let wake_generation = store.project_generation("p").unwrap();

        assert!(still_this_incarnation(
            &store,
            "p",
            wake_generation.as_deref()
        ));
        persist_active(&store, "p", wake_generation).unwrap();
        let row = store.get_project("p").unwrap().unwrap();
        assert_eq!(row.state, ProjectState::Active);
    }

    /// A plain delete during the wake fails the incarnation check (the wake aborts).
    #[test]
    fn a_delete_during_the_wake_fails_the_check() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join("db.redb")).unwrap();
        store.create_project(&project("p")).unwrap();
        let wake_generation = store.project_generation("p").unwrap();
        store.delete_project("p").unwrap();
        assert!(!still_this_incarnation(
            &store,
            "p",
            wake_generation.as_deref()
        ));
        assert!(!still_this_incarnation(&store, "p", None));
    }
}
