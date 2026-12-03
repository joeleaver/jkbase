//! The per-`(project,language)` persistent warm cache (the build VM's `vde` drive), and which
//! toolchains keep it only as captured at the seal.

use super::BuildDeps;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::OwnedMutexGuard;
use tracing::warn;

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
/// pattern). Held across a target's `BuildVm::run` so the cache image is never
/// moved into two jails at once.
async fn cache_lock(deps: &BuildDeps, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    deps.cache_locks
        .lock()
        .await
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Attach the per-`(project,language)` persistent warm cache (the `vde` drive): cargo
/// registry/git, npm/pnpm/yarn stores, etc. survive across builds for fast rebuilds. `lang` is
/// the cache key, `None` when this build takes no warm cache. The image is moved into the
/// jail + back by `build_vm`, so the caller holds the returned per-key guard across the whole
/// target build to serialize same-`(project,language)` targets (rare: usually one server per
/// language); cross-key and cross-project builds still run in parallel. A cache image that
/// can't be provisioned degrades to building without a warm cache.
pub(super) async fn provision(
    deps: &BuildDeps,
    project_id: &str,
    lang: Option<&str>,
    seal_captured: bool,
) -> (Option<OwnedMutexGuard<()>>, Option<PathBuf>) {
    let Some(lang) = lang else {
        return (None, None);
    };
    let lock = cache_lock(deps, &format!("{project_id}/{lang}")).await;
    let guard = lock.lock_owned().await;
    let dir = deps.data_dir.join("buildcache").join(project_id);
    let path = if seal_captured {
        if RETIRED_LIVE_CACHE_KEYS.contains(&lang) {
            let _ = std::fs::remove_file(dir.join(format!("{lang}.img")));
        }
        dir.join(format!("{lang}.sealcap.img"))
    } else {
        dir.join(format!("{lang}.img"))
    };
    // create-once under the lock (no concurrent creation).
    let drive = match jkbase_orch::build_image::build_empty_ext4(
        &path,
        deps.cache_size_bytes,
        deps.uid,
        deps.gid,
    ) {
        Ok(()) => Some(path),
        Err(e) => {
            warn!(project = %project_id, lang = %lang, error = %e,
                  "could not provision build cache image; building without a warm cache");
            None
        }
    };
    (Some(guard), drive)
}
