//! Promotion: deciding whether the cache image a build VM handed back becomes the project's
//! persistent cache (design §6.2, and §6.3–6.4 for a layer cache). Lives here, not in
//! `build_vm` teardown, because only the orchestrator knows whether the project the build
//! started for still exists.

use super::AttachedCache;
use super::layer::{self, QuotaGate};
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
    /// say, the deploy lock was no longer held (P0-BC-2), a layer cache's toolchain is unknown,
    /// or the promotion itself failed.
    Dropped,
    /// A layer cache not kept: with it, the project's storage footprint would be over its quota
    /// (§6.4). The build itself still succeeds.
    OverQuota { footprint: u64 },
}

/// Promote `returned` (from a build that attached `attached`) or drop it.
///
/// MUST run with the per-cache lock (`warm_cache::provision`'s guard) held, so no other
/// promotion or attach of the image interleaves with the renames below, and from inside the
/// build job that holds the project's deploy lock — `lock` checks the latter (P0-BC-2). A layer
/// cache is also held to `gate` and recorded with its toolchain digest and extent hash.
///
/// Crash safety: the old `.meta` is unlinked (durably) BEFORE the new image is renamed in, and
/// the new `.meta` is written (temp + fsync + rename + dir fsync) only AFTER. A crash anywhere in
/// between leaves an image with no `.meta`, which attach deletes — a cold build, never an image
/// paired with a record that isn't its own. The image itself was fsynced by `build_vm`.
pub(crate) async fn promote(
    store: &Store,
    project_id: &str,
    attached: &AttachedCache,
    returned: Option<ReturnedCache>,
    lock: &DeployLockWitness,
    gate: &QuotaGate,
) -> Promotion {
    let image = attached.image.as_path();
    let outcome = match returned {
        None => Promotion::NothingReturned,
        Some(r) => {
            let outcome = if may_promote(store, project_id, &attached.lineage, lock) {
                let (from, attached, gate) = (r.path.clone(), attached.clone(), gate.clone());
                let project = project_id.to_string();
                let done =
                    tokio::task::spawn_blocking(move || keep(&project, &from, &attached, &gate))
                        .await
                        .map_err(std::io::Error::other)
                        .and_then(|r| r);
                done.unwrap_or_else(|e| {
                    warn!(project = %project_id, image = %image.display(), error = %e,
                          "failed to persist the build cache image; next build starts cold");
                    lineage::remove_image(image);
                    Promotion::Dropped
                })
            } else {
                Promotion::Dropped
            };
            if outcome != Promotion::Promoted {
                let _ = std::fs::remove_file(&r.path);
            }
            outcome
        }
    };
    sweep_cache_leftovers(image);
    outcome
}

/// Whether a capture from a build that started under `lineage.generation` may persist now.
fn may_promote(
    store: &Store,
    project_id: &str,
    lineage: &CacheMeta,
    lock: &DeployLockWitness,
) -> bool {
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

/// The blocking half of a promotion that may proceed: for a layer cache, the quota check and
/// its record (toolchain digest + extent hash of `from`); then the install.
fn keep(
    project_id: &str,
    from: &Path,
    attached: &AttachedCache,
    gate: &QuotaGate,
) -> std::io::Result<Promotion> {
    let meta = match &attached.layer {
        None => attached.lineage.clone(),
        Some(policy) => {
            // Firecracker passes no discards, so an image past the rotation mark only grows: it
            // would be dropped at its next attach, so it isn't kept now.
            let md = std::fs::symlink_metadata(from)?;
            if layer::must_rotate(layer::allocated_bytes(&md), md.len()) {
                info!(project = %project_id, "cache image past its rotation mark not kept; next build starts cold");
                return Ok(Promotion::Dropped);
            }
            if let Some(footprint) = gate.over(project_id) {
                info!(project = %project_id, footprint, cap = gate.cap_bytes,
                      "layer cache not kept: the project would be over its storage quota");
                return Ok(Promotion::OverQuota { footprint });
            }
            match layer::promoted_meta(&attached.lineage, policy, from)? {
                Some(meta) => meta,
                None => {
                    warn!(project = %project_id, "toolchain digest unknown; layer cache not kept");
                    return Ok(Promotion::Dropped);
                }
            }
        }
    };
    install(from, &attached.image, &meta)?;
    Ok(Promotion::Promoted)
}

/// Install `from` as `image` with `meta`, in the crash-safe order documented on [`promote`].
fn install(from: &Path, image: &Path, meta: &CacheMeta) -> std::io::Result<()> {
    // Only ever a regular file — `build_vm` checked, but the rename is what makes it ours.
    if !std::fs::symlink_metadata(from)?.is_file() {
        return Err(std::io::Error::other(
            "returned cache is not a regular file",
        ));
    }
    lineage::remove_meta(image)?;
    std::fs::rename(from, image)?;
    lineage::sync_parent(image)?;
    lineage::write_meta(image, meta)
}
