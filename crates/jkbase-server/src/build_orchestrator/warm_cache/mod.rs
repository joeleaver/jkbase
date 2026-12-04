//! The per-`(project,language)` persistent warm cache (the build VM's `vde` drive), and which
//! toolchains keep it only as captured at the seal.
//!
//! Every cache image's life: [`provision`] attaches it (validating its [`lineage`] record, or
//! creating it empty), `build_vm` moves it into the jail and hands back the image to keep, and
//! [`promote`] persists that — or not — all under one per-cache lock.
//!
//! - [`lineage`] — the `.meta` record: project generation + lineage age (P0-BC-1).
//! - [`promote`] — the post-build promotion decision and its crash-safe install.
//! - [`sweep`] — the boot + periodic sweep that ages out idle projects' caches.

pub(crate) mod lineage;
mod promote;
mod sweep;

pub(crate) use promote::promote;
pub use sweep::spawn_sweeper;

use super::BuildDeps;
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
/// already run dependency code online, so this buys them nothing yet.
const SEAL_CAPTURED_TOOLCHAINS: &[&str] = &["rust", "trunk", "jkbuild-function"];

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

pub(super) type CacheLocks =
    tokio::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

async fn lock_for(locks: &CacheLocks, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    locks
        .lock()
        .await
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// The image file of cache `key` (a language, or later a Dockerfile target) in `dir`.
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

/// A cache image attached to one target build: the path handed to `build_vm` and the lineage
/// its promotion records.
#[derive(Debug, Clone)]
pub(super) struct AttachedCache {
    pub(super) image: PathBuf,
    pub(super) lineage: CacheMeta,
}

/// Attach the per-`(project,language)` persistent warm cache (the `vde` drive): cargo
/// registry/git, npm/pnpm/yarn stores, etc. survive across builds for fast rebuilds. `lang` is
/// the cache key, `None` when this build takes no warm cache. The image is moved into the
/// jail and handed back by `build_vm`, so the caller holds the returned per-key guard across
/// the whole target build AND its [`promote`] to serialize same-`(project,language)` targets
/// (rare: usually one server per language); cross-key and cross-project builds still run in
/// parallel. A cache image that can't be provisioned degrades to building without a warm cache.
pub(super) async fn provision(
    deps: &BuildDeps,
    project_id: &str,
    lang: Option<&str>,
    seal_captured: bool,
) -> (Option<OwnedMutexGuard<()>>, Option<AttachedCache>) {
    let Some(lang) = lang else {
        return (None, None);
    };
    let lock = cache_lock(deps, &format!("{project_id}/{lang}")).await;
    let guard = lock.lock_owned().await;
    let dir = deps.data_dir.join("buildcache").join(project_id);
    if seal_captured && RETIRED_LIVE_CACHE_KEYS.contains(&lang) {
        lineage::remove_image(&dir.join(image_name(lang, false)));
    }
    let image = dir.join(image_name(lang, seal_captured));
    // P0-BC-1: the generation is read NOW, at attach, and promotion requires it unchanged. A
    // project that is gone (or a store that can't say) gets no cache at all.
    let generation = match deps.store.project_generation(project_id) {
        Ok(Some(g)) => g,
        Ok(None) => {
            warn!(project = %project_id, "project gone at build start; building without a warm cache");
            return (Some(guard), None);
        }
        Err(e) => {
            warn!(project = %project_id, error = %e,
                  "could not read the project generation; building without a warm cache");
            return (Some(guard), None);
        }
    };
    let attached = attach(&image, &generation, deps.cache_size_bytes, lineage::unix_now(), |path| {
        jkbase_orch::build_image::build_empty_ext4(path, deps.cache_size_bytes, deps.uid, deps.gid)
    });
    match attached {
        Ok(a) => (Some(guard), Some(a)),
        Err(e) => {
            warn!(project = %project_id, lang = %lang, error = %e,
                  "could not provision build cache image; building without a warm cache");
            (Some(guard), None)
        }
    }
}

/// Validate `image` for `generation` and attach it, or delete it and create a fresh empty one
/// (a new lineage) with `create`. An image longer than `max_len` (the configured cache size,
/// all a build's admission set aside for it: `job_need`) is dropped too, so an attached cache
/// never needs more disk than its build VM's slot holds. Caller holds the per-cache lock.
fn attach(
    image: &Path,
    generation: &str,
    max_len: u64,
    now: u64,
    create: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<AttachedCache> {
    // Leftovers of a cancelled earlier run of this cache (captures, returned images).
    jkbase_orch::build_vm::sweep_cache_leftovers(image);
    let present = std::fs::symlink_metadata(image).ok();
    if let Some(m) = present.filter(|m| m.is_file()) {
        match lineage::validate(image, Some(generation), now) {
            Ok(_) if m.len() > max_len => info!(
                image = %image.display(),
                len = m.len(),
                max_len,
                "build cache larger than the configured cache size dropped; building cold"
            ),
            Ok(meta) => {
                return Ok(AttachedCache {
                    image: image.to_path_buf(),
                    lineage: meta,
                });
            }
            Err(why) => info!(image = %image.display(), ?why, "build cache dropped; building cold"),
        }
    }
    // Absent, not a regular file, too large, or stale: start a new lineage from an empty image.
    lineage::remove_image(image);
    if std::fs::symlink_metadata(image).is_ok() {
        anyhow::bail!("{} is not a regular file and can't be removed", image.display());
    }
    create(image)?;
    Ok(AttachedCache {
        image: image.to_path_buf(),
        lineage: CacheMeta::fresh(generation, now),
    })
}

#[cfg(test)]
mod tests;
