//! A Rust target's compile cache (`rust-compile-cache-design.md`): a per-`(project, target)`
//! image holding cargo's `target/`, attached to the build VM as `vdf` only AFTER the seal
//! (`BuildVmConfig::compile_cache`), so the next build of an unchanged or slightly changed app
//! recompiles only what changed.
//!
//! On the host it is one more per-target cache (`cc-{target tag}`) with a
//! [`LayerPolicy`](super::warm_cache::layer::LayerPolicy): the warm-cache machinery's lineage,
//! toolchain digest, extent hash, rotation, quota at promotion, shedding and pruning all apply
//! unchanged. What is its own here:
//!
//! - **Who gets one:** a `rust` or `trunk` toolchain build that runs on a build network (so it
//!   seals) with its seal-captured warm cache attached — the orchestrator's guarantee that
//!   nothing network-up ever reads it. A target that no longer builds with one of those drops
//!   its image.
//! - **Disk:** the guest may grow the image's allocation to its logical size, so that growth is
//!   reserved from the host build-disk budget WITHOUT waiting (granted only if it fits now with
//!   nobody queued, so it never jumps the fair queue), and held until promotion is done. No room
//!   means no compile cache: a cold build, never a refused one.
//! - **Lock order:** the warm-cache lock first, then this one (both held to promotion).

use super::warm_cache::{self, AttachedCache, CacheRequest, layer};
use super::{BuildDeps, BuildNetwork, admission};
use crate::build_disk_budget::DiskReservation;
use jkbase_control::api::DeployLockWitness;
use jkbase_orch::build_vm::ReturnedCache;
use std::path::Path;
use tokio::sync::OwnedMutexGuard;
use tracing::info;

/// Toolchain images (by file stem) whose builds get a compile cache: the ones whose buildpack
/// binds it (`jkbuild::buildpacks::rust_ccache`). Not `jkbuild-function`: its builder has no
/// compile-cache support.
const COMPILE_CACHE_TOOLCHAINS: &[&str] = &["rust", "trunk"];

/// The compile cache's key for the target tagged `tag`.
pub(super) fn key(tag: &str) -> String {
    format!("{}{tag}", layer::COMPILE_KEY_PREFIX)
}

/// The image's logical size: twice the scratch drive, so it can hold one full `target/` plus
/// churn while the guest's room guarantee still leaves a cold build all the room it has today.
/// The attach check (`len == size`) drops images made under an older scratch size.
pub(super) fn size_bytes(scratch_size_bytes: u64) -> u64 {
    scratch_size_bytes.saturating_mul(2)
}

/// Whether `toolchain` builds with a compile cache.
pub(super) fn is_compile_cache_toolchain(toolchain: &Path) -> bool {
    toolchain
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| COMPILE_CACHE_TOOLCHAINS.contains(&s))
}

/// What this build asks of the compile cache: `None` unless the toolchain is one of
/// [`COMPILE_CACHE_TOOLCHAINS`], the build seals (`sealed_network`) and its warm cache is
/// attached and seal-captured (`warm_sealcap`) — what `BuildVmConfig::compile_cache` requires.
pub(super) fn request(
    tag: &str,
    toolchain: &Path,
    toolchain_digest: Option<&str>,
    scratch_size_bytes: u64,
    sealed_network: bool,
    warm_sealcap: bool,
    reset: bool,
) -> Option<CacheRequest> {
    (is_compile_cache_toolchain(toolchain) && sealed_network && warm_sealcap).then(|| CacheRequest {
        key: key(tag),
        // Kept as the guest left it at power-off: nothing network-up ever runs against it.
        seal_captured: false,
        size_bytes: size_bytes(scratch_size_bytes),
        layer: Some(layer::LayerPolicy {
            toolchain_digest: toolchain_digest.map(str::to_string),
        }),
        reset,
    })
}

/// A provisioned compile cache: its lock, the attached image, and its disk growth's
/// reservation. All three are held until [`finish`].
pub(super) struct CompileCache {
    _guard: OwnedMutexGuard<()>,
    pub(super) attached: AttachedCache,
    _disk: DiskReservation,
}

/// The inputs [`provision`] decides on.
pub(super) struct Want<'a> {
    pub tag: &'a str,
    pub toolchain: &'a Path,
    pub toolchain_digest: Option<&'a str>,
    pub scratch_size_bytes: u64,
    /// The warm cache attached to this build is seal-captured.
    pub warm_sealcap: bool,
    pub reset: bool,
    /// The build's host I/O group: a fresh image is formatted in it.
    pub io: &'a jkbase_orch::host_io::BuildIo,
}

/// Provision the target's compile cache, or `None` (the build runs cold, as today). Call with
/// the warm-cache guard already held (lock order). A target whose toolchain no longer takes a
/// compile cache has its image deleted.
pub(super) async fn provision(
    deps: &BuildDeps,
    project_id: &str,
    want: &Want<'_>,
) -> Option<CompileCache> {
    if !is_compile_cache_toolchain(want.toolchain) {
        warm_cache::discard(deps, project_id, &key(want.tag)).await;
        return None;
    }
    let sealed_network = matches!(deps.net, BuildNetwork::On(_));
    let request = request(
        want.tag,
        want.toolchain,
        want.toolchain_digest,
        want.scratch_size_bytes,
        sealed_network,
        want.warm_sealcap,
        want.reset,
    )?;
    let (guard, attached) = warm_cache::provision(deps, project_id, Some(request), want.io).await;
    let (guard, attached) = (guard?, attached?);
    let growth = attached.logical_bytes.saturating_sub(attached.allocated_bytes());
    let tenant = admission::tenant_key(deps, project_id).ok()?;
    let Some(disk) = deps.disk_budget.try_reserve(&tenant, growth).await else {
        info!(project = %project_id, target = want.tag, growth,
              "no build disk free for the compile cache right now; building cold");
        // Untouched: the image stays for the next build.
        return None;
    };
    Some(CompileCache {
        _guard: guard,
        attached,
        _disk: disk,
    })
}

/// Promote (or drop) what the build VM handed back, then release the lock and the disk.
pub(super) async fn finish(
    deps: &BuildDeps,
    project_id: &str,
    cc: CompileCache,
    returned: Option<ReturnedCache>,
    lock: &DeployLockWitness,
    staged: &Path,
) -> Option<String> {
    warm_cache::finish(deps, project_id, &cc.attached, returned, lock, staged).await
}

#[cfg(test)]
#[path = "compile_cache_tests.rs"]
mod tests;
