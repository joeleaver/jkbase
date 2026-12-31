//! One project build, end to end: survey the upload in memory and take the job's whole worst
//! case in one disk admission (`job_need`), then unpack and assemble the non-build artifacts,
//! fan out one build VM per target within the VM slots it was granted, and hand back the
//! staged deployment — or fail atomically, leaving nothing behind. Every host write lands in
//! the job's `JobDisk` or one of its VM slots.

use super::BuildDeps;
use super::admission::tenant_key;
use super::assemble::{assemble_sites, no_site_note, render_sidecars, write_sidecars};
use super::host_writes::VmPool;
use super::job_need::{Planned, job_need};
use super::manifest::{stage_db_file, validate_manifest};
use super::now;
use super::progress::{add_note, seed_targets, update_target};
use super::targets::{TargetSpec, enumerate_targets, target_tag};
use super::vm_build::{BuiltTarget, build_one_target_inner};
use super::workspace::unpack::{Survey, survey, unpack_tar_gz};
use super::workspace::{JobDisk, ops};
use anyhow::{Context, Result, bail};
use jkbase_common::config::{Builder, ProjectConfig};
use jkbase_common::source_globs::DeployIgnore;
use jkbase_control::api::{BuildOptions, DeployLockWitness};
use jkbase_control::store::BuildPhase;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::info;

const UPLOAD: &str = "the uploaded source";

/// The `build_callback` body: run one project build to a fully-assembled artifact
/// directory (or fail atomically). Before its first write the job takes its whole worst case
/// of build disk in ONE admission, fairly per tenant (`job_need`, `build_disk_budget`), scaled
/// down to the build VMs that fit; it never asks the disk budget again. Every host file the
/// build writes is charged to that admission before it is written: its own files to its
/// [`JobDisk`] (workspace + staged deployment), each target's throwaway files to a slot of its
/// [`VmPool`]. Each part goes back as soon as it is known unused (`workspace` module docs,
/// "Progressive release"): intake's unused room after intake, a slot once its files are
/// deleted and no unstarted target can use it, a target's output cap down to what it staged,
/// its build input once deleted; the rest once the job's workspace (and, on failure, staged
/// deployment) is.
///
/// `options.rebuild` bypasses per-target build reuse (every target builds in a VM; the fresh
/// artifacts still refresh the cache) — see `build_cache`; `options.no_cache` also deletes each
/// target's persistent build cache before it attaches. `lock` witnesses the job's deploy
/// lock, which every build-cache promotion requires (P0-BC-2).
pub async fn run_project_build(
    project_id: String,
    build_id: u64,
    source_tar_gz: Vec<u8>,
    options: BuildOptions,
    deps: Arc<BuildDeps>,
    lock: DeployLockWitness,
) -> Result<PathBuf> {
    let tenant = tenant_key(&deps, &project_id)?;
    // The most the upload may unpack to: a deployment past the project's storage quota is
    // refused at activation anyway.
    let limit = deps.store.storage_cap_bytes(&project_id);
    let (source_tar_gz, plan) = tokio::task::spawn_blocking(move || {
        plan(&source_tar_gz, limit).map(|plan| (source_tar_gz, plan))
    })
    .await
    .context("build survey task")??;
    let need = job_need(
        &deps,
        &Planned {
            survey: &plan.survey,
            config: &plan.config,
            specs: &plan.specs,
            sidecars: &plan.sidecars,
        },
    )?;

    let mut files = deps.disk_budget.reserve(&tenant, need.want()).await?;
    let vms = need.vms_in(files.units());
    let vm_disk = files.split_off(vms * need.per_vm);
    info!(
        project_id,
        build_id,
        files = files.units(),
        per_vm = need.per_vm,
        vms,
        "build disk admitted"
    );
    let job = JobDisk::open(
        files,
        deps.data_dir
            .join("builds")
            .join(&project_id)
            .join(build_id.to_string()),
        deps.deploy_dir
            .join(&project_id)
            .join(format!(".staging-build-{build_id}")),
    )
    .await?;
    let pool = VmPool::new(
        job.clone(),
        vm_disk,
        need.per_vm,
        vms as usize,
        plan.specs.len(),
    );
    let result = run_inner(
        &project_id,
        build_id,
        source_tar_gz,
        plan,
        options,
        &deps,
        &job,
        (pool, need.pass, need.targets_files),
        &lock,
    )
    .await;
    let staged = job.staged().to_path_buf();
    job.close(result.is_ok()).await;
    result.map(|()| staged)
}

/// What a job knows before it writes anything: the upload's survey, its manifest (read from
/// the upload in memory and validated), its build targets and the sidecars to stage.
struct Plan {
    survey: Survey,
    config: ProjectConfig,
    specs: Vec<TargetSpec>,
    sidecars: Vec<(PathBuf, Vec<u8>)>,
}

/// Survey the upload and read its plan, writing nothing (blocking: it decompresses it).
fn plan(source_tar_gz: &[u8], limit: u64) -> Result<Plan> {
    let survey = survey(source_tar_gz, limit, UPLOAD).context("survey uploaded source tarball")?;
    let manifest = survey
        .manifest
        .as_deref()
        .context("the uploaded source has no jkbase.toml")?;
    let config: ProjectConfig = std::str::from_utf8(manifest)
        .context("jkbase.toml is not UTF-8")
        .and_then(ProjectConfig::parse)
        .context("load jkbase.toml from uploaded source")?;
    validate_manifest(&config).context("reject unsafe names/paths in jkbase.toml")?;
    let specs = enumerate_targets(&config);
    let sidecars = render_sidecars(&config).context("render config sidecars")?;
    Ok(Plan {
        survey,
        config,
        specs,
        sidecars,
    })
}

/// Unpack and assemble the upload into the job's trees, every write charged: the non-build
/// half of a deploy. Blocking (filesystem-bound).
fn intake(
    job: &JobDisk,
    source_tar_gz: &[u8],
    plan: &Plan,
    project_id: &str,
    build_id: u64,
) -> Result<()> {
    let mut c = job;
    let config = &plan.config;
    // 1. Unpack the source tree, each entry charged before it is written: exactly what the
    //    survey counted, inside the job's admission.
    let src_dir = job.workspace().join("src");
    ops::create_dir_all(&mut c, &src_dir)?;
    // Where the build VMs' runtime files (their console logs) go.
    ops::create_dir_all(&mut c, &job.workspace().join("run"))?;
    unpack_tar_gz(&mut c, source_tar_gz, &src_dir, UPLOAD)
        .context("unpack uploaded source tarball")?;

    // 2. Drop `[project] ignore` paths before anything else reads the tree. The CLI already
    //    left them out, but a git-push archive (or an older CLI) didn't — so the host is what
    //    guarantees an ignored path is never served, mounted in a build, or keyed.
    let ignore = config
        .project
        .as_ref()
        .map_or(&[][..], |p| p.ignore.as_slice());
    let pruned = DeployIgnore::new(ignore)
        .and_then(|ig| ig.prune(&src_dir))
        .context("apply [project] ignore")?;
    if pruned > 0 {
        info!(
            project_id,
            build_id, pruned, "dropped ignored paths from the source"
        );
    }

    // 3. Non-build artifacts into the staged deployment (on the same filesystem as deploy_dir,
    //    so activation renames it into deployments/v{N}): static site content FIRST, then the
    //    host-authored `_`-prefixed sidecars — so a host artifact is always written LAST and a
    //    tenant cannot clobber it via site content (defense-in-depth for B-1; the site link
    //    already refuses `_`-prefixed top-level tenant entries into the root).
    let staged = job.staged();
    assemble_sites(&mut c, config, &src_dir, staged).context("assemble site content")?;
    write_sidecars(&mut c, staged, &plan.sidecars).context("assemble config sidecars")?;
    ops::create_dir_all(&mut c, &staged.join("_functions"))?;
    ops::create_dir_all(&mut c, &staged.join("_servers"))?;
    // Managed DB: stage the schema (+ optional rules) from the source tree into a
    // host-namespaced `_database/` dir with FIXED dest names (the tenant can't pick
    // them). Paths were traversal-guarded in validate_manifest; a missing file fails
    // the deploy here (the source-tree existence check). Both ride into the metadata
    // image and drive the agent's rhypedb supervisor.
    if let Some(db) = config.database.as_ref() {
        let dbdir = staged.join("_database");
        ops::create_dir_all(&mut c, &dbdir)?;
        stage_db_file(&mut c, &src_dir, &db.schema, &dbdir.join("schema.rhype"))?;
        if let Some(rules) = db.rules.as_deref() {
            stage_db_file(&mut c, &src_dir, rules, &dbdir.join("rules.rhype"))?;
        }
    }
    Ok(())
}

/// The job, inside its admission: intake (then release what it didn't use, keeping what the
/// targets may write, `targets_files`), then the fan-out over `pool`'s slots, each target's
/// build input capped at one link pass (`pass`). `pool` is dropped (anything it still holds
/// released) as soon as the last target is done.
#[allow(clippy::too_many_arguments)] // one build's whole context
async fn run_inner(
    project_id: &str,
    build_id: u64,
    source_tar_gz: Vec<u8>,
    plan: Plan,
    options: BuildOptions,
    deps: &Arc<BuildDeps>,
    job: &Arc<JobDisk>,
    (pool, pass, targets_files): (Arc<VmPool>, u64, u64),
    lock: &DeployLockWitness,
) -> Result<()> {
    let plan = {
        let (job, project_id) = (job.clone(), project_id.to_string());
        tokio::task::spawn_blocking(move || {
            intake(&job, &source_tar_gz, &plan, &project_id, build_id).map(|()| plan)
        })
        .await
        .context("build intake task")??
    };
    job.settle(targets_files);
    let Plan { config, specs, .. } = plan;
    // Before any target writes to the record.
    let live = deps.deploy_dir.join(project_id).join("live");
    if let Some(note) = no_site_note(&config, &live) {
        add_note(&deps.store, project_id, build_id, note);
    }
    let config = Arc::new(config);
    let src_dir = job.workspace().join("src");

    // 5. The per-target build work.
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
    // A target that no longer builds with `rust`/`trunk` drops its compile cache in its own
    // build (`compile_cache::provision`); a Dockerfile target never has one.
    let live_layer_keys: Vec<String> = specs
        .iter()
        .map(|s| match s.builder {
            Builder::Dockerfile => super::dockerfile::layer_cache_key(&target_tag(s)),
            _ => super::compile_cache::key(&target_tag(s)),
        })
        .collect();

    // 6. Fan out one build VM per target, each in a slot of the job's pool (which bounds how
    //    many run at once). Collect every result; any failure fails the whole build (atomic).
    let record_lock = Arc::new(Mutex::new(()));
    // Every target's build input hard-links the same unpacked source, so a file shared
    // by several targets is hashed once for the build keys.
    let digests = Arc::new(crate::build_cache::DigestMemo::default());
    let mut set = tokio::task::JoinSet::new();
    for spec in specs {
        let deps = deps.clone();
        let config = config.clone();
        let pool = pool.clone();
        let record_lock = record_lock.clone();
        let digests = digests.clone();
        let job = job.clone();
        let src_dir = src_dir.clone();
        let project_id = project_id.to_string();
        let lock = lock.clone();
        set.spawn(async move {
            let r = build_one_target(
                &spec,
                &config,
                &deps,
                &src_dir,
                &job,
                &project_id,
                build_id,
                &record_lock,
                options,
                &digests,
                &lock,
                &pool,
                pass,
            )
            .await;
            (spec.name.clone(), r)
        });
    }

    let mut failures: Vec<String> = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((name, Ok(()))) => info!(project_id, build_id, target = %name, "target built"),
            Ok((name, Err(e))) => failures.push(format!("{name}: {e:#}")),
            Err(join_err) => failures.push(format!("build task panicked: {join_err}")),
        }
    }
    // Every target is done and its slot's files deleted: whatever VM disk the pool still holds
    // goes back now, not at teardown.
    drop(pool);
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
    let cache_dir = deps.data_dir.join("buildcache").join(project_id);
    super::warm_cache::prune_orphan_layer_caches(
        &cache_dir,
        project_id,
        &deps.cache_locks,
        &live_layer_keys,
    )
    .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)] // shared build context threaded into one VM
async fn build_one_target(
    spec: &TargetSpec,
    config: &Arc<ProjectConfig>,
    deps: &BuildDeps,
    src_dir: &Path,
    job: &Arc<JobDisk>,
    project_id: &str,
    build_id: u64,
    record_lock: &Mutex<()>,
    options: BuildOptions,
    digests: &Arc<crate::build_cache::DigestMemo>,
    lock: &DeployLockWitness,
    pool: &Arc<VmPool>,
    pass: u64,
) -> Result<()> {
    // Queued behind the job's own targets only (`host_writes`).
    let slot = pool.acquire().await;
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

    let outcome = match slot {
        Ok(slot) => {
            build_one_target_inner(
                spec, config, deps, src_dir, job, project_id, build_id, options, digests, lock,
                slot, pass,
            )
            .await
        }
        Err(e) => Err(e),
    };

    match &outcome {
        Ok(BuiltTarget {
            log, provenance, ..
        }) => {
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
    outcome.map(|_| ())
}
