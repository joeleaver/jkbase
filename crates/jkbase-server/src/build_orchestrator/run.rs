//! One project build, end to end: unpack and validate the upload, assemble the non-build
//! artifacts, fan out one build VM per target, and hand back the staged deployment — or fail
//! atomically, leaving nothing behind.

use super::BuildDeps;
use super::assemble::{assemble_sidecars, assemble_sites, unpack_tar_gz};
use super::manifest::{stage_db_file, validate_manifest};
use super::now;
use super::progress::{seed_targets, update_target};
use super::targets::{TargetSpec, enumerate_targets, target_tag};
use super::vm_build::{BuiltTarget, build_one_target_inner};
use anyhow::{Context, Result, bail};
use jkbase_common::config::ProjectConfig;
use jkbase_common::source_globs::DeployIgnore;
use jkbase_control::api::DeployLockWitness;
use jkbase_control::store::BuildPhase;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};
use tracing::info;

/// The `build_callback` body: run one project build to a fully-assembled artifact
/// directory (or fail atomically). Always cleans its scratch workspace; on
/// failure also cleans the staged artifact dir so a failed build leaves no orphan.
///
/// `rebuild` bypasses per-target build reuse (every target builds in a VM; the fresh
/// artifacts still refresh the cache) — see `build_cache`. `lock` witnesses the job's deploy
/// lock, which every build-cache promotion requires (P0-BC-2).
pub async fn run_project_build(
    project_id: String,
    build_id: u64,
    source_tar_gz: Vec<u8>,
    rebuild: bool,
    deps: Arc<BuildDeps>,
    lock: DeployLockWitness,
) -> Result<PathBuf> {
    let workspace = deps
        .data_dir
        .join("builds")
        .join(&project_id)
        .join(build_id.to_string());
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace)
        .with_context(|| format!("create build workspace {}", workspace.display()))?;

    let result =
        run_inner(&project_id, build_id, &source_tar_gz, rebuild, &deps, &workspace, &lock).await;

    // The workspace only holds throwaway source/output images — always reclaim it.
    let _ = std::fs::remove_dir_all(&workspace);
    result
}

async fn run_inner(
    project_id: &str,
    build_id: u64,
    source_tar_gz: &[u8],
    rebuild: bool,
    deps: &Arc<BuildDeps>,
    workspace: &Path,
    lock: &DeployLockWitness,
) -> Result<PathBuf> {
    // 1. Unpack the source tree.
    let src_dir = workspace.join("src");
    std::fs::create_dir_all(&src_dir)?;
    unpack_tar_gz(source_tar_gz, &src_dir).context("unpack uploaded source tarball")?;

    // 2. Parse the manifest from the uploaded source, then reject any
    //    attacker-controlled name/path that could escape the build/deploy tree.
    let config = ProjectConfig::load(&src_dir.join("jkbase.toml"))
        .context("load jkbase.toml from uploaded source")?;
    validate_manifest(&config).context("reject unsafe names/paths in jkbase.toml")?;
    // 2b. Drop `[project] ignore` paths before anything else reads the tree. The CLI already
    //     left them out, but a git-push archive (or an older CLI) didn't — so the host is what
    //     guarantees an ignored path is never served, mounted in a build, or keyed.
    let ignore = config.project.as_ref().map_or(&[][..], |p| p.ignore.as_slice());
    let pruned = DeployIgnore::new(ignore)
        .and_then(|ig| ig.prune(&src_dir))
        .context("apply [project] ignore")?;
    if pruned > 0 {
        info!(project_id, build_id, pruned, "dropped ignored paths from the source");
    }
    let config = Arc::new(config);

    // 3. Staged artifact dir, on the same filesystem as deploy_dir so the
    //    activate step can rename it into deployments/v{N}.
    let staged = deps
        .deploy_dir
        .join(project_id)
        .join(format!(".staging-build-{build_id}"));
    let _ = std::fs::remove_dir_all(&staged);
    std::fs::create_dir_all(&staged)?;

    // The build disk each built target's artifacts take in `staged`: held until the staged
    // deployment is handed back (or deleted, on failure), so it is never unreserved on disk.
    let mut kept: Vec<crate::build_disk_budget::DiskReservation> = Vec::new();
    let assemble_and_build = async {
        // 4. Non-build artifacts: static site content FIRST, then the host-authored
        //    `_`-prefixed sidecars — so a host artifact is always written LAST and a tenant
        //    cannot clobber it via site content (defense-in-depth for B-1; copy_filtered_guarded
        //    already refuses `_`-prefixed top-level tenant entries into the root).
        assemble_sites(&config, &src_dir, &staged).context("assemble site content")?;
        assemble_sidecars(&config, &staged).context("assemble config sidecars")?;
        std::fs::create_dir_all(staged.join("_functions"))?;
        std::fs::create_dir_all(staged.join("_servers"))?;
        // Managed DB: stage the schema (+ optional rules) from the source tree into a
        // host-namespaced `_database/` dir with FIXED dest names (the tenant can't pick
        // them). Paths were traversal-guarded in validate_manifest; a missing file fails
        // the deploy here (the source-tree existence check). Both ride into the metadata
        // image and drive the agent's rhypedb supervisor.
        if let Some(db) = config.database.as_ref() {
            let dbdir = staged.join("_database");
            std::fs::create_dir_all(&dbdir)?;
            stage_db_file(&src_dir, &db.schema, &dbdir.join("schema.rhype"))?;
            if let Some(rules) = db.rules.as_deref() {
                stage_db_file(&src_dir, rules, &dbdir.join("rules.rhype"))?;
            }
        }

        // 5. Enumerate per-target build work.
        let specs = enumerate_targets(&config);
        if specs.is_empty() {
            info!(
                project_id,
                build_id, "no build targets; static/site-only deploy"
            );
            return Ok(());
        }
        // The VM timeout goes on the record so `jkbase deploy` polls as long as a VM may run.
        // A store error reads as the default, as in `build_one_target_inner`.
        let vm_timeout = crate::build_sizing::timeout_for(
            deps.timeout,
            deps.store
                .get_quota(project_id)
                .ok()
                .and_then(|q| q.build_timeout_secs),
        );
        seed_targets(&deps.store, project_id, build_id, &specs, vm_timeout);
        let live_tags: Vec<String> = specs.iter().map(target_tag).collect();

        // 6. Fan out one build VM per target, bounded by a semaphore. Collect
        //    every result; any failure fails the whole build (atomic).
        let sem = Arc::new(Semaphore::new(deps.max_concurrent.max(1)));
        let record_lock = Arc::new(Mutex::new(()));
        // Every target's build input hard-links the same unpacked source, so a file shared
        // by several targets is hashed once for the build keys.
        let digests = Arc::new(crate::build_cache::DigestMemo::default());
        let mut set = tokio::task::JoinSet::new();
        for spec in specs {
            let deps = deps.clone();
            let config = config.clone();
            let sem = sem.clone();
            let record_lock = record_lock.clone();
            let digests = digests.clone();
            let staged = staged.clone();
            let src_dir = src_dir.clone();
            let workspace = workspace.to_path_buf();
            let project_id = project_id.to_string();
            let lock = lock.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await.expect("build semaphore closed");
                let r = build_one_target(
                    &spec,
                    &config,
                    &deps,
                    &src_dir,
                    &workspace,
                    &staged,
                    &project_id,
                    build_id,
                    &record_lock,
                    rebuild,
                    &digests,
                    &lock,
                )
                .await;
                (spec.name.clone(), r)
            });
        }

        let mut failures: Vec<String> = Vec::new();
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((name, Ok(held))) => {
                    kept.extend(held);
                    info!(project_id, build_id, target = %name, "target built")
                }
                Ok((name, Err(e))) => failures.push(format!("{name}: {e:#}")),
                Err(join_err) => failures.push(format!("build task panicked: {join_err}")),
            }
        }
        if !failures.is_empty() {
            bail!(
                "{} build target(s) failed: {}",
                failures.len(),
                failures.join("; ")
            );
        }
        // Every target built or was reused: reclaim the build cache of targets this project
        // no longer declares (renamed or removed).
        crate::build_cache::prune_orphan_targets(&deps.data_dir, project_id, &live_tags);
        Ok(())
    };

    let result = match assemble_and_build.await {
        Ok(()) => Ok(staged),
        Err(e) => {
            let staged = staged.clone();
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&staged)).await;
            Err(e)
        }
    };
    drop(kept);
    result
}

#[allow(clippy::too_many_arguments)] // shared build context threaded into one VM
async fn build_one_target(
    spec: &TargetSpec,
    config: &ProjectConfig,
    deps: &BuildDeps,
    src_dir: &Path,
    workspace: &Path,
    staged: &Path,
    project_id: &str,
    build_id: u64,
    record_lock: &Mutex<()>,
    rebuild: bool,
    digests: &Arc<crate::build_cache::DigestMemo>,
    lock: &DeployLockWitness,
) -> Result<Option<crate::build_disk_budget::DiskReservation>> {
    update_target(
        deps,
        record_lock,
        project_id,
        build_id,
        &spec.name,
        BuildPhase::Building,
        |t| t.started_at = Some(now()),
        None,
    )
    .await;

    let outcome = build_one_target_inner(
        spec, config, deps, src_dir, workspace, staged, project_id, build_id, rebuild, digests,
        lock,
    )
    .await;

    match &outcome {
        Ok(BuiltTarget { log, provenance, .. }) => {
            update_target(
                deps,
                record_lock,
                project_id,
                build_id,
                &spec.name,
                BuildPhase::Succeeded,
                |t| {
                    t.finished_at = Some(now());
                    t.cache_hit = provenance.cache_hit;
                    t.detail = provenance.note.clone();
                    t.cache_key = provenance.cache_key.clone();
                    t.duration_breakdown_ms = provenance.duration_breakdown_ms.clone();
                    t.builder_digest = provenance.builder_digest.clone();
                },
                log.as_deref(),
            )
            .await;
        }
        Err(e) => {
            let detail = format!("{e:#}");
            update_target(
                deps,
                record_lock,
                project_id,
                build_id,
                &spec.name,
                BuildPhase::Failed,
                |t| {
                    t.finished_at = Some(now());
                    t.detail = Some(detail.clone());
                },
                None,
            )
            .await;
        }
    }
    outcome.map(|b| b.kept)
}
