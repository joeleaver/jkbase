//! The persistent build cache (the build VM's `vde` drive): a per-`(project,language)` warm
//! cache, or a per-`(project,target)` Dockerfile layer cache, and which toolchains keep it only
//! as captured at the seal.
//!
//! Every cache image's life: [`provision`] attaches it (validating its [`lineage`] record, and a
//! layer cache's [`layer`] rules, or creating it empty), `build_vm` moves it into the jail and
//! hands back the image to keep, and [`finish`] promotes that — or not — all under one
//! per-cache lock.
//!
//! - [`lineage`] — the `.meta` record: project generation + lineage age (P0-BC-1).
//! - [`layer`] — the layer cache's toolchain, extent-hash, rotation and quota rules (§6.3–6.4).
//! - [`promote`] — the post-build promotion decision and its crash-safe install.
//! - [`sweep`] — the boot + periodic sweep that ages out idle projects' caches.
//! - [`shed`] — deleting layer caches on purpose: those of targets that are gone (after each
//!   build), and all of a project's when a deploy fits its storage quota only without them.

pub(crate) mod layer;
pub(crate) mod lineage;
mod promote;
mod shed;
mod sweep;

pub(crate) use promote::{Promotion, promote};
pub use shed::ProjectLayerCaches;
pub(super) use shed::{discard, prune_orphan_layer_caches};
pub use sweep::spawn_sweeper;

use super::BuildDeps;
use layer::{LayerPolicy, QuotaGate};
use lineage::CacheMeta;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::OwnedMutexGuard;
use tracing::{info, warn};

/// Toolchain images (by file stem) whose builds keep their persistent cache only as
/// captured AT THE SEAL (`BuildVmConfig::persist_cache_from_seal`, design §9 P2-7):
/// every image that carries cargo. Their FETCH (`cargo fetch`) runs no dependency
/// code and unpacks every crate, so the post-seal writes dropped are only cargo
/// bookkeeping — and dropping them is what stops a dependency's offline `build.rs`
/// from planting a `$CARGO_HOME` config or git-db hook that runs in the next build's
/// network-up fetch. Keyed on the IMAGE, not the tenant's `language` string: a
/// function always boots `jkbuild-function` whatever it declares. NOT `go` (GOCACHE is
/// written in compile, so its warm cache would be lost); node/bun/python fetches
/// already run dependency code online, so this buys them nothing yet. `dockerfile`: the
/// layer cache keeps what ran online and drops everything after the seal (§6.1, N3).
const SEAL_CAPTURED_TOOLCHAINS: &[&str] = &["rust", "trunk", "jkbuild-function", "dockerfile"];

/// Cache keys whose pre-seal-capture image (`{key}.img`) is retired. Those images were
/// persisted LIVE, so any of them may already carry a compile-time plant that would run
/// in the next fetch and then be captured forever; seal-captured builds start a fresh
/// `{key}.sealcap.img` and delete the old one. Only keys no uncaptured toolchain builds
/// with — a JS function's `node` key is shared with node servers, whose `node.img` stays.
const RETIRED_LIVE_CACHE_KEYS: &[&str] = &["rust", "trunk"];

pub(super) fn is_seal_captured_toolchain(toolchain: &Path) -> bool {
    toolchain
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| SEAL_CAPTURED_TOOLCHAINS.contains(&s))
}

/// Get-or-create the per-`(project,language)` cache lock (the `LogShipper::project_lock`
/// pattern). Held across a target's `BuildVm::run_returning_cache` AND its promotion, so the
/// cache image is never moved into two jails at once and two promotions never interleave.
async fn cache_lock(deps: &BuildDeps, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    lock_for(&deps.cache_locks, key).await
}

pub(crate) type CacheLocks =
    tokio::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

async fn lock_for(locks: &CacheLocks, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    locks
        .lock()
        .await
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// The image file of cache `key` (a language, or `df-{target}` for a layer cache) in `dir`.
fn image_name(key: &str, seal_captured: bool) -> String {
    if seal_captured {
        format!("{key}.sealcap.img")
    } else {
        format!("{key}.img")
    }
}

/// The cache key an image file belongs to — the inverse of [`image_name`], for the sweep's lock.
fn key_of(image_file: &str) -> Option<&str> {
    let stem = image_file.strip_suffix(".img")?;
    Some(stem.strip_suffix(".sealcap").unwrap_or(stem))
}

/// What one target build asks of the cache drive (`vde`).
#[derive(Debug, Clone)]
pub(super) struct CacheRequest {
    /// The cache key: a language (`rust`), or `df-{target tag}` for a Dockerfile layer cache.
    pub key: String,
    /// The image persists only as captured at the seal (`{key}.sealcap.img`).
    pub seal_captured: bool,
    /// Logical size of a newly created image.
    pub size_bytes: u64,
    /// The layer cache's extra rules (Dockerfile targets only): toolchain, extent hash,
    /// rotation and the quota at promotion.
    pub layer: Option<LayerPolicy>,
    /// `jkbase deploy --no-cache` (D8): delete the image first and start a new lineage.
    pub reset: bool,
}

/// A cache image attached to one target build: the path handed to `build_vm`, the lineage its
/// promotion records, and the rules that promotion applies.
#[derive(Debug, Clone)]
pub(super) struct AttachedCache {
    pub(super) image: PathBuf,
    pub(super) lineage: CacheMeta,
    /// The attached image's own length: what its guest can fill, so what the VM's
    /// `RLIMIT_FSIZE` must allow (admission reads the same length).
    pub(super) logical_bytes: u64,
    pub(super) layer: Option<LayerPolicy>,
}

impl AttachedCache {
    /// The bytes the attached image holds on the host now (0 if it can't be read: the caller
    /// then reserves its whole logical size).
    pub(super) fn allocated_bytes(&self) -> u64 {
        std::fs::symlink_metadata(&self.image).map_or(0, |m| layer::allocated_bytes(&m))
    }
}

/// Attach the target's persistent cache (the `vde` drive): a per-`(project,language)` warm
/// cache (cargo registry/git, npm/pnpm/yarn stores, …) or a per-`(project,target)` Dockerfile
/// layer cache. `None` when this build takes no cache. The image is moved into the jail and
/// handed back by `build_vm`, so the caller holds the returned per-key guard across the whole
/// target build AND its [`finish`] to serialize same-key targets (rare: usually one server per
/// language); cross-key and cross-project builds still run in parallel. A cache image that
/// can't be provisioned degrades to building without one.
pub(super) async fn provision(
    deps: &BuildDeps,
    project_id: &str,
    request: Option<CacheRequest>,
    io: &jkbase_orch::host_io::BuildIo,
) -> (Option<OwnedMutexGuard<()>>, Option<AttachedCache>) {
    let Some(request) = request else {
        return (None, None);
    };
    let key = request.key.clone();
    let lock = cache_lock(deps, &format!("{project_id}/{key}")).await;
    let guard = lock.lock_owned().await;
    let dir = deps.data_dir.join("buildcache").join(project_id);
    if request.seal_captured && RETIRED_LIVE_CACHE_KEYS.contains(&key.as_str()) {
        lineage::remove_image(&dir.join(image_name(&key, false)));
    }
    let image = dir.join(image_name(&key, request.seal_captured));
    // P0-BC-1: the generation is read NOW, at attach, and promotion requires it unchanged. A
    // project that is gone (or a store that can't say) gets no cache at all.
    let generation = match deps.store.project_generation(project_id) {
        Ok(Some(g)) => g,
        Ok(None) => {
            warn!(project = %project_id, "project gone at build start; building without a build cache");
            return (Some(guard), None);
        }
        Err(e) => {
            warn!(project = %project_id, error = %e,
                  "could not read the project generation; building without a build cache");
            return (Some(guard), None);
        }
    };
    // Off the async workers: the layer cache's extent hash reads up to its allocated size, and
    // creating an image runs mkfs.
    let (uid, gid, io) = (deps.uid, deps.gid, io.clone());
    let attached = tokio::task::spawn_blocking(move || {
        attach(&image, &request, &generation, lineage::unix_now(), |path| {
            jkbase_orch::build_image::build_empty_ext4(path, request.size_bytes, uid, gid, &io)
        })
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r);
    match attached {
        Ok(a) => (Some(guard), Some(a)),
        Err(e) => {
            warn!(project = %project_id, key = %key, error = %format!("{e:#}"),
                  "could not provision build cache image; building without one");
            (Some(guard), None)
        }
    }
}

/// Validate `image` for `generation` (and, for a layer cache, its [`layer`] rules) and attach
/// it, or delete it and create a fresh empty one (a new lineage) with `create`. An image longer
/// than `request.size_bytes` is dropped too: that size is all its build's admission set aside
/// for the cache (`job_need::cache_bytes`), so an attached cache never needs more disk than
/// its build VM's slot holds. Caller holds the per-cache lock.
fn attach(
    image: &Path,
    request: &CacheRequest,
    generation: &str,
    now: u64,
    create: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<AttachedCache> {
    // Leftovers of a cancelled earlier run of this cache (captures, returned images).
    jkbase_orch::build_vm::sweep_cache_leftovers(image);
    let max_len = request.size_bytes;
    let present = std::fs::symlink_metadata(image)
        .ok()
        .filter(|m| m.is_file());
    if let Some(m) = present {
        let checked = if request.reset {
            info!(image = %image.display(), "build cache reset on request (--no-cache); building cold");
            None
        } else if m.len() > max_len {
            info!(
                image = %image.display(),
                len = m.len(),
                max_len,
                "build cache larger than its configured size dropped; building cold"
            );
            None
        } else {
            match validate(image, request, generation, now) {
                Ok(meta) => Some(meta),
                Err(why) => {
                    info!(image = %image.display(), ?why, "build cache dropped; building cold");
                    None
                }
            }
        };
        if let Some(meta) = checked {
            return Ok(AttachedCache {
                image: image.to_path_buf(),
                lineage: meta,
                logical_bytes: m.len(),
                layer: request.layer.clone(),
            });
        }
    }
    // Absent, not a regular file, stale, too large or reset: start a new lineage from an empty
    // image.
    lineage::remove_image(image);
    if std::fs::symlink_metadata(image).is_ok() {
        anyhow::bail!(
            "{} is not a regular file and can't be removed",
            image.display()
        );
    }
    // A layer cache whose toolchain is unknown could never be checked at its next attach.
    if request
        .layer
        .as_ref()
        .is_some_and(|l| l.toolchain_digest.is_none())
    {
        anyhow::bail!("the toolchain image's digest is unknown; no layer cache for this build");
    }
    create(image)?;
    Ok(AttachedCache {
        image: image.to_path_buf(),
        lineage: CacheMeta::fresh(generation, now),
        logical_bytes: std::fs::symlink_metadata(image)?.len(),
        layer: request.layer.clone(),
    })
}

/// The attach rule for an image at rest: its lineage, then the layer rules if it is one.
fn validate(
    image: &Path,
    request: &CacheRequest,
    generation: &str,
    now: u64,
) -> Result<CacheMeta, lineage::Stale> {
    let meta = lineage::validate(image, Some(generation), now)?;
    if let Some(policy) = &request.layer {
        layer::validate(image, &meta, policy, request.size_bytes)?;
    }
    Ok(meta)
}

/// Promote (or drop) what the build VM handed back, still under the per-cache guard and inside
/// the deploy-lock-holding job (`lock`). `staged` is the deployment this build is staging: the
/// layer cache's quota check counts it. Returns the note for the build record when the capture
/// was not kept for the quota.
pub(super) async fn finish(
    deps: &BuildDeps,
    project_id: &str,
    attached: &AttachedCache,
    returned: Option<jkbase_orch::build_vm::ReturnedCache>,
    lock: &jkbase_control::api::DeployLockWitness,
    staged: &Path,
) -> Option<String> {
    let gate = QuotaGate {
        data_dir: deps.data_dir.clone(),
        staged: staged.to_path_buf(),
        cap_bytes: crate::data_disk::disk_cap_bytes(&deps.store, project_id),
    };
    let what = match attached.image.file_name().and_then(|n| n.to_str()) {
        Some(n) if n.starts_with(layer::COMPILE_KEY_PREFIX) => "compile cache",
        _ => "layer cache",
    };
    let image = attached.image.display();
    // INFO each outcome: on a live host this line and the build log are the only record of
    // whether the next build of this target can start warm.
    match promote(&deps.store, project_id, attached, returned, lock, &gate).await {
        Promotion::OverQuota { footprint } => {
            info!(project = %project_id, cache = what, %image, footprint,
                  "cache not kept: over the storage quota");
            Some(format!(
                "{what} not kept: storage quota (the project would use {} of its {})",
                gib(footprint),
                gib(gate.cap_bytes)
            ))
        }
        Promotion::Promoted => {
            info!(project = %project_id, cache = what, %image, "cache kept for the next build");
            None
        }
        Promotion::NothingReturned => {
            info!(project = %project_id, cache = what, %image,
                  "cache: nothing came back from the build VM (see the build VM's reason above)");
            None
        }
        Promotion::Dropped => {
            info!(project = %project_id, cache = what, %image, "cache dropped at promotion");
            None
        }
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

#[cfg(test)]
mod tests;
