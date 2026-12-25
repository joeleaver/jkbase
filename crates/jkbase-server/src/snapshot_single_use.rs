//! Hibernation snapshots are SINGLE-USE. A snapshot is guest RAM frozen against a data disk's
//! exact bytes; once any guest has run on that disk since (a restored guest's clock resync fires
//! timers, a DB flushes), resuming the old RAM onto the newer disk corrupts the filesystem/DB.
//!
//! So the record is CONSUMED — removed from the store in one write transaction — under the
//! platform lock BEFORE a wake restores or cold-boots anything ([`take_restore_plan`]). Every exit
//! after that point (success, an aborted commit, a panic, the wake future being dropped when a
//! client disconnects or an L4 timeout fires, a host crash) then leaves no record to restore; the
//! next restorable snapshot is the one the next hibernate writes. Correctness no longer depends on
//! each exit path of the wake remembering to invalidate.
//!
//! The FILES go after the restore attempt ([`ConsumedSnapshot::remove_files`]), best-effort: once
//! the record is gone they are inert. Each hibernation writes into its own fresh directory
//! ([`new_snapshot_dir`], `snapshots/<id>/h-<nanos>`), never into a previous one's, so:
//! - removing a consumed snapshot's directory can never delete a NEWER snapshot — a later
//!   hibernate never writes there;
//! - a hibernate never writes into the mem file a restored guest may still have mapped (Firecracker
//!   maps it MAP_PRIVATE; unlinking it under the mapping is safe, rewriting it in place is not).
//!
//! Files a dropped wake never got to remove are collected by the next successful hibernate
//! ([`publish_snapshot`]), which removes everything under `snapshots/<id>` except its own new
//! directory. Snapshots written by older binaries in the legacy in-place layout are retired once
//! at boot ([`drop_legacy_snapshot_records`]): those binaries kept the record while the restored
//! guest ran, so a legacy record can't be told apart from a stale one.

use crate::vm_identity::{VmRole, split_vm_id};
use crate::wake::snapshot_restore_decision;
use anyhow::Result;
use jkbase_control::store::{SnapshotMeta, Store};
use std::path::{Path, PathBuf};

/// `snapshots/<vm id>`: the directory holding every snapshot (current or leftover) of one VM.
pub(crate) fn snapshots_root(data_dir: &Path, vm_id: &str) -> PathBuf {
    jkbase_common::vm_paths::snapshots(data_dir, vm_id)
}

/// The deployment version a VM's snapshot is stamped with at hibernate and compared against on
/// wake: the BASE project's (a DB VM has no project row of its own), which is the version its
/// metadata image was built at, so fast-restore stays viable within a deploy version.
pub(crate) fn deployment_version(store: &Store, data_dir: &Path, vm_id: &str) -> Option<u64> {
    let (base, role) = split_vm_id(vm_id);
    match role {
        VmRole::App | VmRole::Db => store.get_project(base).ok().flatten()?.current_version,
        // No deployment: what it runs is its image.
        VmRole::Mail => crate::mail_vm::image_version(data_dir, vm_id),
    }
}

/// A directory under `root` no earlier hibernation has used, for the next snapshot's files.
/// Named by wall-clock nanos for readability; uniqueness comes from the existence check, not the
/// clock (a step back can't land on a leftover directory).
pub(crate) fn new_snapshot_dir(root: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let mut dir = root.join(format!("h-{nanos}"));
    let mut n = 0u32;
    while dir.exists() {
        n += 1;
        dir = root.join(format!("h-{nanos}-{n}"));
    }
    dir
}

/// Persist a freshly written snapshot's record, then remove everything else under `root`: the
/// leftovers of a wake that was dropped before removing its consumed files, a superseded
/// hibernate's inert directory, legacy in-place files. Run under the platform lock (the caller
/// holds it for `store`), so no other hibernate of this VM can be publishing concurrently.
///
/// If the record can't be saved the snapshot is unusable: the record is removed (fail open — the
/// next wake cold-boots) and its directory is collected with the rest. Returns whether it saved.
pub(crate) async fn publish_snapshot(store: &Store, root: &Path, meta: &SnapshotMeta) -> bool {
    let saved = match store.save_snapshot_meta(meta) {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(project = %meta.project_id, error = %e,
                "persisting snapshot meta failed; settling without a snapshot (cold boot next)");
            let _ = store.remove_snapshot_meta(&meta.project_id);
            false
        }
    };
    let keep = saved
        .then(|| {
            Path::new(&meta.snapshot_path)
                .parent()
                .map(Path::to_path_buf)
        })
        .flatten();
    remove_entries_except(&meta.project_id, root, keep.as_deref()).await;
    saved
}

async fn remove_entries_except(project_id: &str, root: &Path, keep: Option<&Path>) {
    let Ok(mut entries) = tokio::fs::read_dir(root).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if keep == Some(path.as_path()) {
            continue;
        }
        let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
        let res = if is_dir {
            tokio::fs::remove_dir_all(&path).await
        } else {
            tokio::fs::remove_file(&path).await
        };
        if let Err(e) = res
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(project = %project_id, path = %path.display(), error = %e, "removing superseded snapshot files failed");
        }
    }
}

/// A snapshot whose record has been consumed: restorable by THIS wake only, and only from
/// [`Self::meta`]. Its files are removed by [`Self::remove_files`] once the restore has loaded
/// them (or straight away when it won't be restored).
pub(crate) struct ConsumedSnapshot {
    root: PathBuf,
    meta: SnapshotMeta,
}

impl ConsumedSnapshot {
    pub(crate) fn meta(&self) -> &SnapshotMeta {
        &self.meta
    }

    /// Remove the consumed snapshot's files, and its per-hibernation directory when it has one
    /// strictly inside `root` (a legacy record's files sit directly in `root`, beside nothing
    /// else of value; only they are removed). Safe while a restored Firecracker maps the mem file.
    pub(crate) async fn remove_files(&self) {
        let pid = &self.meta.project_id;
        let files = [&self.meta.snapshot_path, &self.meta.mem_file_path];
        for f in files {
            if let Err(e) = tokio::fs::remove_file(f).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(project = %pid, file = %f, error = %e, "removing consumed snapshot file failed");
            }
        }
        if let Some(dir) = Path::new(&self.meta.snapshot_path).parent()
            && dir != self.root
            && dir.starts_with(&self.root)
            && let Err(e) = tokio::fs::remove_dir_all(dir).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(project = %pid, dir = %dir.display(), error = %e, "removing consumed snapshot dir failed");
        }
    }
}

/// What a wake will boot: the consumed snapshot (if there was a record), and whether it is
/// restorable (`restore_hash` = the rootfs blob it ran against) or why not (`outcome`).
pub(crate) struct RestorePlan {
    pub(crate) consumed: Option<ConsumedSnapshot>,
    pub(crate) restore_hash: Option<String>,
    pub(crate) outcome: &'static str,
}

/// Consume the VM's snapshot record and decide restore-vs-cold-boot from what was consumed. Call
/// under the platform lock, immediately before anything boots over the data disk — restore OR
/// cold boot: a cold boot moves the disk past the snapshot just the same. After `Ok`, no record
/// remains, whatever happens to the wake. `Err` (the store write failed) means nothing was
/// consumed, and the caller must not boot.
///
/// `disk_grown`: the data disk was just grown, which a restored guest (believing the old size)
/// would never pick up — such a snapshot is consumed but not restored.
pub(crate) fn take_restore_plan(
    store: &Store,
    vm_id: &str,
    root: &Path,
    current_version: Option<u64>,
    cas_dir: &Path,
    disk_grown: bool,
) -> Result<RestorePlan> {
    let consumed = store
        .take_snapshot_meta(vm_id)?
        .map(|meta| ConsumedSnapshot {
            root: root.to_path_buf(),
            meta,
        });
    let (mut restore_hash, mut outcome) =
        snapshot_restore_decision(consumed.as_ref().map(|c| &c.meta), current_version, cas_dir);
    if disk_grown && restore_hash.is_some() {
        restore_hash = None;
        outcome = "skipped_disk_grown";
    }
    Ok(RestorePlan {
        consumed,
        restore_hash,
        outcome,
    })
}

/// Whether a record points into the legacy in-place layout (`snapshots/<id>/snapshot`) rather
/// than a per-hibernation directory (`snapshots/<id>/h-…/snapshot`).
fn is_legacy_layout(meta: &SnapshotMeta) -> bool {
    let parent = Path::new(&meta.snapshot_path).parent();
    let named =
        |p: Option<&Path>, name: &str| p.and_then(Path::file_name).is_some_and(|n| n == name);
    named(parent, &meta.project_id) && named(parent.and_then(Path::parent), "snapshots")
}

/// Boot migration, before anything can wake a VM: retire every snapshot record in the legacy
/// in-place layout, and its files. Binaries before single-use snapshots kept a snapshot's record
/// while the guest restored from it ran (and after it crashed), so a legacy record may describe
/// RAM older than its disk; there is no way to tell which, so none is restored — each such VM
/// cold-boots once. An unparseable record is removed too (it could never restore). Records in
/// the per-hibernation layout were written by this scheme and are kept. Returns how many were
/// retired.
pub(crate) fn drop_legacy_snapshot_records(store: &Store) -> Result<usize> {
    let mut retired = 0;
    for id in store.list_snapshot_ids()? {
        let legacy = match store.get_snapshot_meta(&id) {
            Ok(Some(meta)) if is_legacy_layout(&meta) => Some(meta),
            Ok(_) => continue,
            Err(e) => {
                tracing::warn!(project = %id, error = %e, "removing unparseable snapshot record");
                None
            }
        };
        store.remove_snapshot_meta(&id)?;
        retired += 1;
        if let Some(meta) = legacy {
            for f in [&meta.snapshot_path, &meta.mem_file_path] {
                if let Err(e) = std::fs::remove_file(f)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(project = %id, file = %f, error = %e, "removing legacy snapshot file failed");
                }
            }
        }
    }
    Ok(retired)
}

#[cfg(test)]
#[path = "snapshot_single_use_tests.rs"]
mod tests;
