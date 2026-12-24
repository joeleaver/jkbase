use super::*;
use crate::boot_reconcile::backfill_domains;
use crate::platform::{PlatformState, VmLifecycle};
use crate::rootfs_cas;
use jkbase_control::store::{Project, ProjectState};
use std::sync::Arc;
use tokio::sync::Mutex;

const HASH: char = 'b';

/// A data dir with the rootfs blob a snapshot is stamped against, and a store.
fn fixture(data: &Path) -> (Store, PathBuf, PathBuf) {
    let cas = data.join("base-rootfs");
    std::fs::create_dir_all(&cas).unwrap();
    std::fs::write(
        rootfs_cas::blob_path(&cas, &HASH.to_string().repeat(64)),
        b"rootfs",
    )
    .unwrap();
    let store = Store::open(&data.join("db.redb")).unwrap();
    (store, cas, snapshots_root(data, "p"))
}

/// What a hibernate does: write the snapshot files into a fresh directory, then publish them.
async fn hibernate(store: &Store, root: &Path) -> SnapshotMeta {
    let dir = new_snapshot_dir(root);
    std::fs::create_dir_all(&dir).unwrap();
    let (snap, mem) = (dir.join("snapshot"), dir.join("mem"));
    std::fs::write(&snap, b"s").unwrap();
    std::fs::write(&mem, b"m").unwrap();
    let meta = SnapshotMeta {
        project_id: "p".into(),
        snapshot_path: snap.to_string_lossy().into_owned(),
        mem_file_path: mem.to_string_lossy().into_owned(),
        created_at: 0,
        vcpu_count: 1,
        mem_size_mib: 1024,
        base_rootfs_hash: Some(HASH.to_string().repeat(64)),
        deployment_version: Some(3),
    };
    assert!(publish_snapshot(store, root, &meta).await);
    meta
}

fn plan(store: &Store, root: &Path, cas: &Path) -> RestorePlan {
    take_restore_plan(store, "p", root, Some(3), cas, false).unwrap()
}

/// The wake future is dropped right after the snapshot was consumed — mid-restore, as when a
/// client disconnects or the L4 wake timeout fires, so no exit path of the wake runs. The next
/// wake still cold-boots: the record went with the consume, not with any cleanup after it.
#[tokio::test]
async fn a_wake_dropped_after_consuming_never_lets_the_snapshot_restore_again() {
    let root_dir = tempfile::tempdir().unwrap();
    let (store, cas, root) = fixture(root_dir.path());
    hibernate(&store, &root).await;

    let wake = async {
        let first = plan(&store, &root, &cas);
        assert_eq!(first.outcome, "restored");
        // "Restoring": the guest resumes and runs; the wake never gets further.
        std::future::pending::<()>().await;
        drop(first);
    };
    let dropped = tokio::time::timeout(std::time::Duration::from_millis(20), wake).await;
    assert!(
        dropped.is_err(),
        "the wake future was cancelled mid-restore"
    );

    let next = plan(&store, &root, &cas);
    assert!(next.consumed.is_none());
    assert_eq!((next.restore_hash, next.outcome), (None, "coldboot_fresh"));
}

/// A cold boot consumes the record too: a snapshot that was not restorable this time (here the
/// disk was grown) can't become restorable later, after the cold-booted guest moved the disk on.
#[tokio::test]
async fn a_cold_boot_consumes_the_snapshot() {
    let root_dir = tempfile::tempdir().unwrap();
    let (store, cas, root) = fixture(root_dir.path());
    hibernate(&store, &root).await;

    let grown = take_restore_plan(&store, "p", &root, Some(3), &cas, true).unwrap();
    assert!(grown.consumed.is_some());
    assert_eq!(
        (grown.restore_hash, grown.outcome),
        (None, "skipped_disk_grown")
    );
    assert_eq!(plan(&store, &root, &cas).outcome, "coldboot_fresh");
}

/// hibernate → wake → hibernate → wake restores the SECOND snapshot. The consumed first
/// snapshot's cleanup runs late (after the second hibernate published), the worst order: it must
/// remove only its own files, never the newer snapshot's.
#[tokio::test]
async fn the_next_hibernation_restores_and_late_cleanup_spares_it() {
    let root_dir = tempfile::tempdir().unwrap();
    let (store, cas, root) = fixture(root_dir.path());
    let first_meta = hibernate(&store, &root).await;

    let first = plan(&store, &root, &cas);
    assert_eq!(first.outcome, "restored");
    let second_meta = hibernate(&store, &root).await;
    first.consumed.as_ref().unwrap().remove_files().await;
    assert!(!Path::new(&first_meta.snapshot_path).exists());

    let second = plan(&store, &root, &cas);
    assert_eq!(second.outcome, "restored", "the newer snapshot survived");
    let consumed = second.consumed.as_ref().unwrap();
    assert_eq!(consumed.meta().snapshot_path, second_meta.snapshot_path);
    consumed.remove_files().await;
    let left: Vec<_> = std::fs::read_dir(&root).unwrap().collect();
    assert!(
        left.is_empty(),
        "consumed snapshots leave nothing behind: {left:?}"
    );
}

/// A hibernate collects what earlier wakes left behind (a cut-short wake's consumed directory, a
/// legacy in-place pair) and keeps only the snapshot it just published.
#[tokio::test]
async fn publishing_collects_leftovers_and_keeps_the_new_snapshot() {
    let root_dir = tempfile::tempdir().unwrap();
    let (store, cas, root) = fixture(root_dir.path());
    let leftover = hibernate(&store, &root).await;
    drop(plan(&store, &root, &cas)); // consumed, files never removed
    std::fs::write(root.join("snapshot"), b"legacy").unwrap();
    std::fs::write(root.join("mem"), b"legacy").unwrap();

    let fresh = hibernate(&store, &root).await;
    assert!(!Path::new(&leftover.snapshot_path).exists());
    assert!(!root.join("snapshot").exists() && !root.join("mem").exists());
    let entries: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(
        entries,
        vec![
            Path::new(&fresh.snapshot_path)
                .parent()
                .unwrap()
                .to_path_buf()
        ]
    );
}

/// A restored guest runs, then the host crashes (no hibernate, no abort). On the next start the
/// boot migration and reconcile re-mark the project Hibernated, and its wake cold-boots: nothing
/// is left that could resume the old RAM onto the disk the guest wrote.
#[tokio::test]
async fn crash_after_resume_then_reconcile_cold_boots() {
    let root_dir = tempfile::tempdir().unwrap();
    let data = root_dir.path();
    let (store, cas, root) = fixture(data);
    std::fs::create_dir_all(data.join("hosting").join("p").join("live")).unwrap();
    store
        .create_project(&Project {
            id: "p".into(),
            name: "p".into(),
            tenant_id: Some("t".into()),
            current_version: Some(3),
            state: ProjectState::Hibernated,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    hibernate(&store, &root).await;

    // The wake consumes and resumes; the guest commits and runs (the row goes Active)...
    assert_eq!(plan(&store, &root, &cas).outcome, "restored");
    let mut row = store.get_project("p").unwrap().unwrap();
    row.state = ProjectState::Active;
    store.update_project(&row).unwrap();
    // ...then the host dies. Next start:
    assert_eq!(drop_legacy_snapshot_records(&store).unwrap(), 0);
    let platform = Arc::new(Mutex::new(PlatformState::for_test(data, store)));
    backfill_domains(&platform, &jkbase_proxy::new_domain_map()).await;

    let plat = platform.lock().await;
    assert_eq!(plat.vm_states.get("p"), Some(&VmLifecycle::Hibernated));
    let next = plan(&plat.store, &root, &cas);
    assert_eq!((next.restore_hash, next.outcome), (None, "coldboot_fresh"));
}

/// Records an older binary wrote in the in-place layout are retired at boot (with their files):
/// that binary kept a record while the guest restored from it ran, so none can be trusted. A
/// record in the per-hibernation layout is kept and still restores.
#[tokio::test]
async fn boot_retires_legacy_layout_records_only() {
    let root_dir = tempfile::tempdir().unwrap();
    let (store, cas, root) = fixture(root_dir.path());
    let current = hibernate(&store, &root).await;

    let legacy_root = snapshots_root(root_dir.path(), "q");
    std::fs::create_dir_all(&legacy_root).unwrap();
    let (snap, mem) = (legacy_root.join("snapshot"), legacy_root.join("mem"));
    std::fs::write(&snap, b"s").unwrap();
    std::fs::write(&mem, b"m").unwrap();
    store
        .save_snapshot_meta(&SnapshotMeta {
            project_id: "q".into(),
            snapshot_path: snap.to_string_lossy().into_owned(),
            mem_file_path: mem.to_string_lossy().into_owned(),
            ..current.clone()
        })
        .unwrap();

    assert_eq!(drop_legacy_snapshot_records(&store).unwrap(), 1);
    assert!(store.get_snapshot_meta("q").unwrap().is_none());
    assert!(!snap.exists() && !mem.exists());
    assert_eq!(plan(&store, &root, &cas).outcome, "restored");
}
