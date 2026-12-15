//! A warm compile must never fail where a cold one builds (design §4.3). Cargo's freshness
//! checks cover what lives in `target/`, but not what a build script left in the source tree: a
//! fresh workspace lacks a generated file whose build-script run the cache still holds as fresh,
//! and rustc then can't find it. So a compile that fails with a warm cache bound clears the cache
//! and runs once more, cold, in the same build. A genuine compile error then costs a cold build,
//! as every build did before the cache; a cold retry that builds marks the cache cold-only
//! ([`super::COLD_ONLY`]) so later builds skip the doomed warm attempt.

use crate::buildpack::{BuildContext, BuildOutput, Buildpack};
use anyhow::{Context, Result};
use std::path::Path;

/// Run `bp`'s compile, retrying it once cold when it failed against a warm compile cache.
/// `layers` is emptied before the retry: a rust/trunk compile writes only there.
pub fn compile_falling_back_cold(
    bp: &dyn Buildpack,
    ctx: &mut BuildContext,
    layers: &Path,
    log: impl Fn(&str),
) -> Result<BuildOutput> {
    let first = bp.compile(ctx).context("compile phase");
    let Err(warm_err) = first else { return first };
    let Some(cc) = ctx.compile_cache.as_mut().filter(|cc| cc.bound_warm()) else {
        return Err(warm_err);
    };
    log(&format!(
        "jkbuild: compile failed with a warm compile cache ({warm_err:#}); retrying once from a cold one\n"
    ));
    if let Err(e) = cc.clear_for_cold_retry() {
        // No marker: the host deletes the image. The retry builds on scratch, as without a cache.
        log(&format!("jkbuild: compile cache: could not be cleared ({e}); retrying without it (the next build starts cold)\n"));
        ctx.compile_cache = None;
    }
    let _ = std::fs::remove_dir_all(layers);
    std::fs::create_dir_all(layers).context("recreate the layers dir for the cold retry")?;
    let retried = bp.compile(ctx).context("compile phase (cold retry)");
    if retried.is_ok()
        && let Some(cc) = ctx.compile_cache.as_ref()
        && let Err(e) = cc.mark_cold_only()
    {
        log(&format!("jkbuild: compile cache: could not be marked cold-only ({e})\n"));
    }
    retried
}
