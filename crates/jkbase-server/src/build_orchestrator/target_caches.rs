//! A target build's persistent caches, provisioned together before its VM boots and promoted
//! together after it exits: the `vde` cache (the language's warm cache, or a Dockerfile target's
//! layer cache) and, for a Rust target, the `vdf` compile cache. Their guards are held across the
//! whole target build and both promotions, in lock order: the `vde` cache's, then the compile
//! cache's.

use super::compile_cache::{self, CompileCache};
use super::warm_cache::{self, AttachedCache, is_seal_captured_toolchain};
use super::{BuildDeps, dockerfile};
use jkbase_control::api::DeployLockWitness;
use jkbase_orch::build_vm::BuildVmExit;
use jkbase_orch::host_io::BuildIo;
use std::path::{Path, PathBuf};
use tokio::sync::OwnedMutexGuard;

/// What decides a target's caches.
pub(super) struct For<'a> {
    pub tag: &'a str,
    pub is_dockerfile: bool,
    pub toolchain: &'a Path,
    pub toolchain_lang: Option<&'a str>,
    pub toolchain_digest: Option<&'a str>,
    pub scratch_size_bytes: u64,
    /// `jkbase deploy --no-cache`.
    pub reset: bool,
    /// The build's host I/O group: a fresh cache image is formatted in it.
    pub io: &'a BuildIo,
}

/// A target's provisioned caches (either may be absent: the build then runs without it).
pub(super) struct TargetCaches {
    _guard: Option<OwnedMutexGuard<()>>,
    pub(super) cache: Option<AttachedCache>,
    pub(super) compile: Option<CompileCache>,
    /// The `vde` cache persists only as captured at the seal.
    pub(super) seal_captured: bool,
}

impl TargetCaches {
    pub(super) async fn provision(deps: &BuildDeps, project_id: &str, t: &For<'_>) -> Self {
        let seal_captured = is_seal_captured_toolchain(t.toolchain);
        let request = dockerfile::cache_request(
            deps.cache_size_bytes,
            t.is_dockerfile,
            t.tag,
            t.toolchain_lang,
            seal_captured,
            t.toolchain_digest,
            t.reset,
        );
        let (guard, cache) = warm_cache::provision(deps, project_id, request, t.io).await;
        let compile = compile_cache::provision(
            deps,
            project_id,
            &compile_cache::Want {
                tag: t.tag,
                toolchain: t.toolchain,
                toolchain_digest: t.toolchain_digest,
                scratch_size_bytes: t.scratch_size_bytes,
                warm_sealcap: seal_captured && cache.is_some(),
                reset: t.reset,
                io: t.io,
            },
        )
        .await;
        Self {
            _guard: guard,
            cache,
            compile,
            seal_captured,
        }
    }

    /// The `vde` drive's image.
    pub(super) fn cache_drive(&self) -> Option<PathBuf> {
        self.cache.as_ref().map(|c| c.image.clone())
    }

    /// The compile cache's image (`BuildVmConfig::compile_cache`).
    pub(super) fn compile_cache(&self) -> Option<PathBuf> {
        self.compile.as_ref().map(|c| c.attached.image.clone())
    }

    /// The largest attached image's own length: what the guest can fill, so what the VM's
    /// `RLIMIT_FSIZE` must allow.
    pub(super) fn largest_image_bytes(&self) -> u64 {
        let cache = self.cache.as_ref().map_or(0, |c| c.logical_bytes);
        cache.max(self.compile.as_ref().map_or(0, |c| c.attached.logical_bytes))
    }

    /// Promote (or drop) what the VM handed back — failed runs included — under the guards and,
    /// P0-BC-2, inside the deploy-lock-holding job (`lock`). Returns the build record's note for
    /// a cache the storage quota kept from persisting. Takes the run's result back out of `exit`.
    pub(super) async fn finish(
        self,
        deps: &BuildDeps,
        project_id: &str,
        exit: BuildVmExit,
        lock: &DeployLockWitness,
        staged: &Path,
    ) -> (anyhow::Result<jkbase_orch::build_vm::BuildRun>, Option<String>) {
        let mut notes = Vec::new();
        if let Some(attached) = &self.cache {
            notes.extend(warm_cache::finish(deps, project_id, attached, exit.cache, lock, staged).await);
        }
        if let Some(cc) = self.compile {
            notes.extend(
                compile_cache::finish(deps, project_id, cc, exit.compile_cache, lock, staged).await,
            );
        }
        (exit.result, notes.into_iter().reduce(|a, b| format!("{a}; {b}")))
    }
}
