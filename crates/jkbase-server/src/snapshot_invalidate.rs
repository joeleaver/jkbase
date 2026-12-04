//! Making a hibernation snapshot unrestorable once the disk it was taken against may have moved
//! on. A snapshot is guest RAM frozen against a data disk's exact bytes; once any guest has run on
//! that disk since (a restored guest's clock resync fires timers, a DB flushes), resuming the old
//! RAM onto the newer disk corrupts the filesystem/DB. So every path that lets a guest run and
//! then throws the VM away (a poisoned restore, an aborted wake) must invalidate the snapshot.
//!
//! Fail-safe ordering: the RECORD goes first, because [`crate::wake::snapshot_restore_decision`]
//! never restores without one; the files go second, because it also refuses when either file is
//! missing. Invalidation therefore holds if EITHER step succeeds, and only a store write failing
//! together with an unlink failing leaves a restorable snapshot — which is logged at error level.
//! The record step is synchronous (the platform lock is held for the store); the file step is
//! async and runs after the caller drops the lock.

use jkbase_control::store::Store;
use std::path::{Path, PathBuf};

/// A snapshot whose record [`drop_snapshot_record`] has already tried to remove; finish with
/// [`StaleSnapshot::remove_files`].
#[must_use = "the snapshot files must still be removed (remove_files)"]
pub(crate) struct StaleSnapshot {
    project_id: String,
    dir: PathBuf,
    /// The record's own file paths, when it could be read: removed explicitly as well, so a record
    /// pointing outside `dir` (it never should) still loses its files.
    files: Vec<PathBuf>,
    record_removed: bool,
}

/// Step one, under the platform lock: remove the project's snapshot record. Reads the record
/// first so its file paths are known to step two.
pub(crate) fn drop_snapshot_record(store: &Store, project_id: &str, dir: &Path) -> StaleSnapshot {
    let files = match store.get_snapshot_meta(project_id) {
        Ok(Some(m)) => vec![
            PathBuf::from(m.snapshot_path),
            PathBuf::from(m.mem_file_path),
        ],
        Ok(None) => Vec::new(),
        Err(e) => {
            tracing::warn!(project = %project_id, error = %e, "reading snapshot record to invalidate it failed");
            Vec::new()
        }
    };
    let record_removed = match store.remove_snapshot_meta(project_id) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(project = %project_id, error = %e, "removing stale snapshot record failed; removing its files instead");
            false
        }
    };
    StaleSnapshot {
        project_id: project_id.to_string(),
        dir: dir.to_path_buf(),
        files,
        record_removed,
    }
}

impl StaleSnapshot {
    /// Step two, with the lock released: remove the snapshot dir and the record's files. Returns
    /// whether a restore is now refused (record gone, or no file the record could name remains).
    pub(crate) async fn remove_files(self) -> bool {
        if let Err(e) = tokio::fs::remove_dir_all(&self.dir).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(project = %self.project_id, dir = %self.dir.display(), error = %e, "removing stale snapshot dir failed");
        }
        for f in &self.files {
            if let Err(e) = tokio::fs::remove_file(f).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(project = %self.project_id, file = %f.display(), error = %e, "removing stale snapshot file failed");
            }
        }
        // With the record unreadable its paths are unknown, so only an absent dir counts.
        let files_gone = if self.files.is_empty() {
            !self.dir.exists()
        } else {
            self.files.iter().any(|f| !f.exists())
        };
        let refused = self.record_removed || files_gone;
        if !refused {
            tracing::error!(project = %self.project_id, "stale snapshot could NOT be invalidated (record and files both survive); the next wake may resume stale memory onto a newer disk");
        }
        refused
    }
}

/// Both steps for a caller that may hold the store across the file removal (tests, or a caller
/// without the platform lock to release).
#[cfg(test)]
pub(crate) async fn invalidate_snapshot(store: &Store, project_id: &str, dir: &Path) -> bool {
    drop_snapshot_record(store, project_id, dir)
        .remove_files()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rootfs_cas;
    use crate::wake::snapshot_restore_decision;
    use jkbase_control::store::SnapshotMeta;

    /// A data dir holding a fully restorable snapshot for project `p` at deployment version 3.
    fn restorable(root: &Path) -> (Store, PathBuf, PathBuf) {
        let cas = root.join("base-rootfs");
        std::fs::create_dir_all(&cas).unwrap();
        let hash = "b".repeat(64);
        std::fs::write(rootfs_cas::blob_path(&cas, &hash), b"rootfs").unwrap();
        let dir = root.join("snapshots").join("p");
        std::fs::create_dir_all(&dir).unwrap();
        let (snap, mem) = (dir.join("snapshot"), dir.join("mem"));
        std::fs::write(&snap, b"s").unwrap();
        std::fs::write(&mem, b"m").unwrap();
        let store = Store::open(&root.join("db.redb")).unwrap();
        store
            .save_snapshot_meta(&SnapshotMeta {
                project_id: "p".into(),
                snapshot_path: snap.to_string_lossy().into_owned(),
                mem_file_path: mem.to_string_lossy().into_owned(),
                created_at: 0,
                vcpu_count: 1,
                mem_size_mib: 1024,
                base_rootfs_hash: Some(hash),
                deployment_version: Some(3),
            })
            .unwrap();
        let meta = store.get_snapshot_meta("p").unwrap();
        assert_eq!(
            snapshot_restore_decision(meta.as_ref(), Some(3), &cas).1,
            "restored",
            "fixture must start restorable"
        );
        (store, dir, cas)
    }

    /// After invalidation the next wake's decision is a cold boot: record and files both gone.
    #[tokio::test]
    async fn invalidated_snapshot_is_never_restored() {
        let root = tempfile::tempdir().unwrap();
        let (store, dir, cas) = restorable(root.path());

        assert!(invalidate_snapshot(&store, "p", &dir).await);

        let meta = store.get_snapshot_meta("p").unwrap();
        assert!(meta.is_none(), "record must be gone");
        assert!(!dir.exists(), "snapshot dir must be gone");
        assert_eq!(
            snapshot_restore_decision(meta.as_ref(), Some(3), &cas),
            (None, "coldboot_fresh")
        );
    }

    /// The files step alone refuses a restore: a record that survived (its removal failed) whose
    /// files are gone is never restored, and `remove_files` reports the invalidation as held.
    #[tokio::test]
    async fn removed_files_refuse_restore_even_if_the_record_survives() {
        let root = tempfile::tempdir().unwrap();
        let (store, dir, cas) = restorable(root.path());
        let meta = store.get_snapshot_meta("p").unwrap();

        // Simulate the record removal failing: step two runs with the record still present.
        let stale = StaleSnapshot {
            project_id: "p".into(),
            dir: dir.clone(),
            files: Vec::new(),
            record_removed: false,
        };
        assert!(stale.remove_files().await);
        assert_eq!(
            snapshot_restore_decision(meta.as_ref(), Some(3), &cas).1,
            "skipped_snapshot_files_missing"
        );
    }

    /// Nothing removable and the record surviving is reported as NOT invalidated.
    #[tokio::test]
    async fn surviving_record_and_files_are_reported() {
        let root = tempfile::tempdir().unwrap();
        let (_store, dir, _cas) = restorable(root.path());
        // A `dir` that is not the snapshot's (so the real files survive) and named files that
        // can't be unlinked (a directory is not a file).
        let decoy = root.path().join("decoy");
        std::fs::create_dir_all(dir.join("keep")).unwrap();
        let stale = StaleSnapshot {
            project_id: "p".into(),
            dir: decoy,
            files: vec![dir.join("keep")],
            record_removed: false,
        };
        assert!(!stale.remove_files().await);
    }
}
