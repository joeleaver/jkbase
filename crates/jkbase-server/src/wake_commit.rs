//! The end of a wake: the checks that decide whether a booted VM may be committed to Running, and
//! [`abort_wake`], which throws one away when it may not.

use crate::data_disk::{DiskLeaseGuard, close_pin};
use crate::handoff;
use crate::platform::PlatformState;
use crate::vm_launch::frees_disk;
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
/// data-disk writer couldn't be recorded, or its state couldn't be persisted. SIGKILL the FC FIRST
/// and release the guard AWAITED — not via the fire-and-forget Drop backstop, whose deferred
/// detach could later `losetup -d` a recreated same-slug VM's live device. The platform lock is
/// dropped first so the release's losetup I/O isn't held under the mutex. No handoff was written
/// this wake (that happens at commit), but a stale one from a prior incarnation must not survive a
/// delete-during-wake, so it is removed defensively.
///
/// The hibernation snapshot needs nothing here: the wake consumed its record before booting
/// (see [`crate::snapshot_single_use`]), so the guest being thrown away — which has run on the
/// data disk — leaves no snapshot a later wake could resume onto it. That holds equally for the
/// exits that never reach this function (a panic).
///
/// **`Waking` is left as it is**, for the driver's [`WakingGuard`] to end once this returns, throttled
/// like any failed wake (so traffic at a deleted project can't drive serial boots). However long the
/// stop takes, no other wake begins before it is over: it would use the same TAP and disk. For a mail
/// VM whose end can't be proven, "over" is that its disk is held for the next start's reap.
///
/// [`WakingGuard`]: crate::wake::WakingGuard
pub(crate) async fn abort_wake(
    plat: tokio::sync::MutexGuard<'_, PlatformState>,
    project_id: &str,
    mut vm: VmInstance,
    disk_guard: Option<DiskLeaseGuard>,
    runtime_dir: &Path,
) {
    let disk = plat.data_disk.clone();
    let platform = tokio::sync::MutexGuard::mutex(&plat);
    drop(plat);
    let stopped = vm.stop().await; // synchronous-to-death before detaching the disk it maps
    if let Some(g) = disk_guard {
        let dead = frees_disk(project_id, &stopped);
        if dead && close_pin(&disk, project_id).await.is_ok() {
            g.release().await; // detach + lease release inline; disarms so Drop no-ops
        } else {
            let mut plat = platform.lock().await;
            plat.disk_tokens.insert(project_id.to_string(), g.hold());
            let store = plat.store.clone();
            drop(plat);
            if !dead {
                crate::mail_vm::cut_off(&store, project_id).await;
            }
        }
    }
    handoff::remove(runtime_dir, project_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adoption::{proc_alive_at, proc_starttime};
    use crate::platform::VmLifecycle;
    use crate::rootfs_cas;
    use crate::snapshot_single_use::{snapshots_root, take_restore_plan};
    use crate::wake::WakingGuard;
    use jkbase_control::store::{Project, SnapshotMeta, is_project_write_conflict};
    use std::sync::Arc;
    use std::time::Duration;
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
            offsite_backup: false,
        }
    }

    /// A wake that RESTORED the guest and then failed to commit (the Active write or
    /// `set_writer_pid` failed, or the project was deleted) is thrown away by `abort_wake`: the
    /// VM is stopped, the wake's state cleared and throttled, but not before: a wake beside a stop
    /// that takes long would use the same TAP and disk. The restored guest may have written its
    /// data disk, and no snapshot survives to resume onto it — the wake consumed it.
    #[tokio::test]
    async fn abort_after_restore_stops_the_vm_and_leaves_no_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path();
        let cas = data.join("base-rootfs");
        std::fs::create_dir_all(&cas).unwrap();
        let hash = "b".repeat(64);
        std::fs::write(rootfs_cas::blob_path(&cas, &hash), b"rootfs").unwrap();
        let snapshot_root = snapshots_root(data, "p");
        let dir = snapshot_root.join("h-1");
        std::fs::create_dir_all(&dir).unwrap();
        let (snap, mem) = (dir.join("snapshot"), dir.join("mem"));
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
        let plan = take_restore_plan(&store, "p", &snapshot_root, Some(3), &cas, false).unwrap();
        assert_eq!(
            (plan.restore_hash.as_deref(), plan.outcome),
            (Some(hash.as_str()), "restored")
        );

        // The "restored VM": a real process standing in for its Firecracker, adopted by pid so
        // `stop()` SIGKILLs it and confirms its death. Until a thread reaps it, it is a zombie that
        // `proc_alive_at` still counts as alive: a stop that takes long.
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id();
        let starttime = proc_starttime(pid).unwrap();
        let runtime_dir = data.join("run");
        let vm = VmInstance::adopt("p", &runtime_dir, pid, starttime, None);

        let platform = Arc::new(Mutex::new(PlatformState::for_test(data, store)));
        let mut plat = platform.lock().await;
        plat.vm_states.insert("p".into(), VmLifecycle::Waking);
        let guard = WakingGuard::new(platform.clone(), "p".into());
        let abort = abort_wake(plat, "p", vm, None, &runtime_dir);
        tokio::pin!(abort);
        let slow = tokio::time::timeout(Duration::from_millis(300), &mut abort);
        assert!(slow.await.is_err(), "the VM isn't dead yet");
        let waking = |plat: &PlatformState| plat.vm_states.get("p") == Some(&VmLifecycle::Waking);
        assert!(waking(&*platform.lock().await), "another wake could begin");

        let reaper = std::thread::spawn(move || child.wait());
        abort.await;
        assert!(waking(&*platform.lock().await), "the driver ends it");
        guard.failed().await;
        reaper.join().unwrap().unwrap();
        assert!(!proc_alive_at(pid, starttime), "the VM must be stopped");
        let plat = platform.lock().await;
        let next =
            take_restore_plan(&plat.store, "p", &snapshot_root, Some(3), &cas, false).unwrap();
        assert_eq!(
            (next.restore_hash, next.outcome),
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
