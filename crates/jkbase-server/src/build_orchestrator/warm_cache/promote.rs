//! Promotion: deciding whether the cache image a build VM handed back becomes the project's
//! persistent cache (design §6.2). Lives here, not in `build_vm` teardown, because only the
//! orchestrator knows whether the project the build started for still exists.

use super::lineage::{self, CacheMeta};
use jkbase_control::api::DeployLockWitness;
use jkbase_control::store::Store;
use jkbase_orch::build_vm::{ReturnedCache, sweep_cache_leftovers};
use std::path::Path;
use tracing::{error, info, warn};

/// What [`promote`] did with a returned image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Promotion {
    /// Nothing came back (no capture, or the VM never got the cache).
    NothingReturned,
    /// The image is the persistent cache now, with its `.meta`.
    Promoted,
    /// Discarded: the project is gone or is another incarnation (P0-BC-1), the store couldn't
    /// say, the deploy lock was no longer held (P0-BC-2), or the promotion itself failed.
    Dropped,
}

/// Promote `returned` (from a build that attached `image` with `lineage`) or drop it.
///
/// MUST run with the per-cache lock (`warm_cache::provision`'s guard) held, so no other
/// promotion or attach of `image` interleaves with the renames below, and from inside the build
/// job that holds the project's deploy lock — `lock` checks the latter (P0-BC-2).
///
/// Crash safety: the old `.meta` is unlinked (durably) BEFORE the new image is renamed in, and
/// the new `.meta` is written (temp + fsync + rename + dir fsync) only AFTER. A crash anywhere in
/// between leaves an image with no `.meta`, which attach deletes — a cold build, never an image
/// paired with a record that isn't its own. The image itself was fsynced by `build_vm`.
pub(crate) async fn promote(
    store: &Store,
    project_id: &str,
    image: &Path,
    lineage: &CacheMeta,
    returned: Option<ReturnedCache>,
    lock: &DeployLockWitness,
) -> Promotion {
    let outcome = match returned {
        None => Promotion::NothingReturned,
        Some(r) => {
            if may_promote(store, project_id, lineage, lock) {
                let (from, to, meta) = (r.path.clone(), image.to_path_buf(), lineage.clone());
                let done = tokio::task::spawn_blocking(move || install(&from, &to, &meta))
                    .await
                    .map_err(std::io::Error::other)
                    .and_then(|r| r);
                match done {
                    Ok(()) => Promotion::Promoted,
                    Err(e) => {
                        warn!(project = %project_id, image = %image.display(), error = %e,
                              "failed to persist the build cache image; next build starts cold");
                        lineage::remove_image(image);
                        let _ = std::fs::remove_file(&r.path);
                        Promotion::Dropped
                    }
                }
            } else {
                let _ = std::fs::remove_file(&r.path);
                Promotion::Dropped
            }
        }
    };
    sweep_cache_leftovers(image);
    outcome
}

/// Whether a capture from a build that started under `lineage.generation` may persist now.
fn may_promote(store: &Store, project_id: &str, lineage: &CacheMeta, lock: &DeployLockWitness) -> bool {
    if !lock.is_held() {
        // Unreachable while promotion runs inside the build job; if a refactor ever moves it
        // out, fail closed rather than write into a tree a delete may be purging.
        error!(project = %project_id, "build cache promotion outside the deploy lock; dropping it");
        return false;
    }
    match store.project_generation(project_id) {
        Ok(Some(g)) if g == lineage.generation => true,
        Ok(_) => {
            info!(project = %project_id,
                  "project deleted or recreated during its build; build cache dropped");
            false
        }
        Err(e) => {
            warn!(project = %project_id, error = %e,
                  "could not read the project generation; build cache dropped");
            false
        }
    }
}

/// Install `from` as `image` with `meta`, in the crash-safe order documented on [`promote`].
fn install(from: &Path, image: &Path, meta: &CacheMeta) -> std::io::Result<()> {
    // Only ever a regular file — `build_vm` checked, but the rename is what makes it ours.
    if !std::fs::symlink_metadata(from)?.is_file() {
        return Err(std::io::Error::other("returned cache is not a regular file"));
    }
    lineage::remove_meta(image)?;
    std::fs::rename(from, image)?;
    lineage::sync_parent(image)?;
    lineage::write_meta(image, meta)
}
