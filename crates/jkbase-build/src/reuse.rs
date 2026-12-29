//! Per-target build reuse: the build key, recreating a target's staged output from a cache
//! entry, and the provenance a build (or reuse) records.

use super::BuildDeps;
use super::collect::{
    BuiltServerManifest, install_static_tarball, is_safe_blob_filename, write_server_manifest,
};
use super::targets::{TargetSpec, kind_name};
use super::toolchain::toolchain_builder_digest;
use super::workspace::{Charge, TargetWrites, ops};
use anyhow::{Result, bail, ensure};
use jkbase_common::config::{Builder, ProjectConfig};
use jkbase_control::store::TargetKind;
use jkbase_orch::build_output;
use std::path::Path;
use std::sync::Arc;
use tracing::warn;

/// The target's build key (see `build_cache`), or `None` when one can't be computed — the
/// toolchain digest is unavailable, or hashing the input failed — in which case the target
/// simply builds and nothing is cached (never a wrong reuse).
pub(super) async fn compute_build_key(
    spec: &TargetSpec,
    toolchain: &Path,
    toolchain_digest: Option<&str>,
    deps: &BuildDeps,
    input_dir: &Path,
    digests: &Arc<crate::build_cache::DigestMemo>,
    resolved_language: Option<&str>,
) -> Option<String> {
    let toolchain_digest = toolchain_digest?;
    // A function's `.cwasm` is compiled by the agent binary, so a new agent is a new artifact.
    let agent_digest = match (spec.kind, deps.agent_bin.as_deref()) {
        (TargetKind::Function, Some(agent)) => Some(toolchain_builder_digest(agent).await?),
        _ => None,
    };
    let (dir, memo) = (input_dir.to_path_buf(), digests.clone());
    let hashed = tokio::task::spawn_blocking(move || crate::build_cache::tree_digest(&dir, &memo))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
    let tree = match hashed {
        Ok(t) => t,
        Err(e) => {
            warn!(target = %spec.name, error = %format!("{e:#}"), "could not hash build input; building without reuse");
            return None;
        }
    };
    let toolchain_file = toolchain.file_name().and_then(|f| f.to_str()).unwrap_or_default();
    Some(crate::build_cache::build_key(&crate::build_cache::KeyInputs {
        version: crate::build_cache::BUILD_KEY_VERSION,
        kind: kind_name(spec.kind),
        name: &spec.name,
        context_subdir: &spec.context_subdir,
        build_subdir: &spec.build_subdir,
        // The RESOLVED language: it picks the toolchain and stamps a server's runtime layer.
        language: resolved_language,
        builder: match spec.builder {
            Builder::Auto => "auto",
            Builder::Dockerfile => "dockerfile",
        },
        dockerfile: spec.dockerfile.as_deref(),
        fetch_stage: spec.fetch_stage.as_deref(),
        exclude: &spec.exclude,
        toolchain: (toolchain_file, toolchain_digest),
        agent: agent_digest.as_deref(),
        tree: &tree,
    }))
}

/// Recreate a target's staged output from a verified build-cache entry, exactly as its build's
/// collection did — under the CURRENT jkbase.toml (a server's port/health/volumes/command, a
/// site's placement). The entry's files were sha256-verified by `TargetCache::lookup`.
///
/// Every write is charged to `w` (the job's ledger, capped at the output drive's size: the cap
/// the build's collection would share). Cached files are hard-linked and charged in full (the
/// cache may prune them while the deployment's link lives); a file that can't be linked fails
/// the reuse, and the target builds, rather than being copied. Runs on the blocking pool.
pub(super) fn reuse_artifact(
    entry: &crate::build_cache::CacheEntry,
    entry_dir: &Path,
    tag: &str,
    config: &ProjectConfig,
    spec: &TargetSpec,
    w: &mut TargetWrites,
) -> Result<()> {
    use crate::build_cache::CachedArtifact;
    let staged = w.job().staged().to_path_buf();
    match (&entry.artifact, spec.kind) {
        (
            CachedArtifact::Server { app_file, app_digest, cmd, env, working_dir, resolved_language },
            TargetKind::Server,
        ) => {
            ensure!(is_safe_blob_filename(app_file), "unsafe cached app layer filename {app_file:?}");
            // The blob's name is its content address: the verified file must match it.
            let want = app_digest.strip_prefix("sha256:").unwrap_or(app_digest);
            ensure!(
                app_file == &format!("sha256-{want}.erofs") && entry.files.get("app.erofs").map(String::as_str) == Some(want),
                "cached app layer {app_file:?} does not match its digest"
            );
            ops::link_foreign(w, &entry_dir.join("app.erofs"), &staged.join("_layers").join(app_file))?;
            let built = BuiltServerManifest { cmd: cmd.clone(), env: env.clone(), working_dir: working_dir.clone() };
            write_server_manifest(w, config, spec, app_file, app_digest, &built, resolved_language.as_deref())
        }
        (CachedArtifact::Static, TargetKind::Static) => {
            install_static_tarball(&entry_dir.join("static.tar.gz"), tag, config, spec, w)
        }
        (CachedArtifact::Function, TargetKind::Function) => {
            let dest = staged.join("_functions").join(format!("{}.wasm", spec.name));
            ops::link_foreign(w, &entry_dir.join("function.wasm"), &dest)?;
            if entry.files.contains_key("function.cwasm") {
                ops::link_foreign(w, &entry_dir.join("function.cwasm"), &dest.with_extension("cwasm"))?;
            }
            Ok(())
        }
        _ => bail!("cached artifact kind does not match target kind"),
    }
}

/// Build provenance folded into the target record on success: the cache outcome +
/// per-phase timings the in-VM exporter reports, plus the sha256 of the toolchain
/// image this target built with.
#[derive(Debug, Default)]
pub(super) struct BuildProvenance {
    pub(super) cache_hit: bool,
    /// A tenant-visible note about this target's build (today: the `exclude` advice).
    pub(super) note: Option<String>,
    pub(super) cache_key: Option<String>,
    pub(super) duration_breakdown_ms: std::collections::BTreeMap<String, u64>,
    pub(super) builder_digest: Option<String>,
}

/// Read the in-VM exporter's `/cache.json` ([`jkbuild_types::CacheMeta`]: cache
/// key/hit + per-phase timings), degrading to defaults when it is absent or
/// unparseable. A build without it is valid — the in-VM cache keying may not be
/// populated yet — so this never fails the build over provenance.
/// Read in memory, capped, never dumped to the host disk.
pub(super) fn read_cache_meta(
    output_img: &Path,
    io: &jkbase_orch::host_io::BuildIo,
) -> jkbuild_types::CacheMeta {
    let class = jkbase_orch::host_io::IoClass::Build(io);
    build_output::read_whole(
        output_img,
        jkbuild_types::out::CACHE,
        super::collect::SMALL_JSON_MAX,
        class,
    )
    .ok()
    .flatten()
    .and_then(|b| serde_json::from_slice::<jkbuild_types::CacheMeta>(&b).ok())
    .unwrap_or_default()
}
