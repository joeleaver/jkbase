//! One target, built in its own ephemeral jailed VM: resolve its input and toolchain, reuse
//! an identical earlier build when the key matches, otherwise boot the VM (sized, metered,
//! network-leased and sealed), then read its artifact back into the staged deployment.

use super::collect::collect_artifact;
use super::host_writes::{TargetScratch, VmSlot};
use super::job_need::SOURCE_IMAGE_HEADROOM_MIB;
use super::manifest::resolve_in_source;
use super::net::refused_build_vm;
use super::quota::{
    BUILD_QUOTA_OVERDRAFT_SECS, billable_build_secs, build_quota_state, build_quota_tripped,
    warn_if_build_quota_low,
};
use super::reuse::{BuildProvenance, compute_build_key, read_cache_meta, reuse_artifact};
use super::targets::{TargetSpec, config_section, kind_name, sanitize, target_tag};
use super::toolchain::{detect_language, toolchain_builder_digest};
use super::warm_cache::is_seal_captured_toolchain;
use super::workspace::{JobDisk, TargetWrites};
use super::{BuildDeps, BuildNetwork, admission, dockerfile, lease::SharedLease, now, warm_cache};
use anyhow::{Context, Result, bail};
use jkbase_common::config::{Builder, ProjectConfig};
use jkbase_control::api::{BuildOptions, DeployLockWitness};
use jkbase_control::store::TargetKind;
use jkbase_orch::build_image::{build_ro_ext4_sized, ro_ext4_size_bytes};
use jkbase_orch::build_output;
use jkbase_orch::build_vm::{BuildOutcome, BuildVm, BuildVmConfig};
use std::path::Path;
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Per-target log slice pulled from the output drive into the record.
const TARGET_LOG_CAP: usize = 16 * 1024;

/// A target that built (or was reused).
pub(super) struct BuiltTarget {
    /// The captured build-log tail, for the build record.
    pub log: Option<Vec<u8>>,
    pub provenance: BuildProvenance,
}

/// Build one target in its own jailed VM and place its artifact into the job's staged
/// deployment. Its throwaway host files are deleted before its build-disk reservation is
/// released, on every path; what it placed in the staged deployment stays charged to the job.
#[allow(clippy::too_many_arguments)] // shared build context threaded into one VM
pub(super) async fn build_one_target_inner(
    spec: &TargetSpec,
    config: &Arc<ProjectConfig>,
    deps: &BuildDeps,
    src_dir: &Path,
    job: &Arc<JobDisk>,
    project_id: &str,
    build_id: u64,
    options: BuildOptions,
    digests: &Arc<crate::build_cache::DigestMemo>,
    lock: &DeployLockWitness,
    slot: VmSlot,
    pass: u64,
) -> Result<BuiltTarget> {
    let tag = target_tag(spec);
    let workspace = job.workspace();
    // The build input (`{tag}.input`, in the scratch): one link pass over the upload, set aside
    // by the job's admission; given back whole once the scratch delete has removed it.
    let mut input = Some(TargetWrites::new(job.clone(), pass));
    let mut scratch = TargetScratch::new(
        slot,
        [
            "input",
            "source.img",
            "output.img",
            "static.tar.gz",
            "static-tree",
        ]
        .iter()
        .map(|f| workspace.join(format!("{tag}.{f}")))
        .collect(),
    );
    let built = build_target(
        spec,
        config,
        deps,
        src_dir,
        job,
        project_id,
        build_id,
        options,
        digests,
        lock,
        &mut scratch,
        &mut input,
    )
    .await;
    if scratch.finish().await
        && let Some(input) = input
    {
        input.deleted();
    }
    built
}

#[allow(clippy::too_many_arguments)] // shared build context threaded into one VM
async fn build_target(
    spec: &TargetSpec,
    config: &Arc<ProjectConfig>,
    deps: &BuildDeps,
    src_dir: &Path,
    job: &Arc<JobDisk>,
    project_id: &str,
    build_id: u64,
    options: BuildOptions,
    digests: &Arc<crate::build_cache::DigestMemo>,
    lock: &DeployLockWitness,
    scratch: &mut TargetScratch,
    input: &mut Option<TargetWrites>,
) -> Result<BuiltTarget> {
    let workspace = job.workspace();
    // The CONTEXT dir is what becomes the RO image and is mounted at /src; the build
    // runs in `build_subdir` WITHIN it. With `context` unset, `context_subdir` is the
    // source and `build_subdir` is "." — identical to the historical single-subdir mount.
    // Resolved (and confined) so a symlinked context can't mount host files into the build.
    let context_path = resolve_in_source(src_dir, &spec.context_subdir, "build context")
        .with_context(|| format!("target '{}'", spec.name))?
        .filter(|p| p.is_dir())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "build context dir '{}' not found for target '{}'",
                spec.context_subdir,
                spec.name
            )
        })?;
    let tag = target_tag(spec);
    // Dockerfile builds pick the dedicated `dockerfile` toolchain image (buildah &c.)
    // and do NOT language-detect (a Dockerfile carries its own runtime). The in-VM
    // lifecycle is steered by `jkbase.builder`, not `jkbase.lang`.
    let is_dockerfile = spec.builder == Builder::Dockerfile;
    let (scratch_size_bytes, output_size_bytes) = dockerfile::drive_sizes(deps, is_dockerfile);
    // What this target leaves in the staged deployment — a reuse's replay, then (should the
    // reuse fail partway) its build's collection — together at most its output drive's size,
    // which the job's admission set aside for it (`job_need`).
    let mut writes = TargetWrites::new(job.clone(), output_size_bytes);
    // The build INPUT: the context minus this target's exclusions (other sites' committed
    // content, jkbase.toml, its `exclude` globs), hard-linked. It is BOTH what the RO source
    // image is built from AND what the build key hashes — so an excluded change can neither
    // be missed by the key nor seen by the build (see `build_cache`).
    let input_dir = workspace.join(format!("{tag}.input"));
    // Paths inside the context this target probably doesn't build from (a sibling site's
    // committed content, jkbase.toml). Advisory only — but if a REBUILD turns out to be
    // caused by nothing else, the tenant is told to `exclude` them (see below).
    let hints = crate::build_cache::exclusion_hints(
        config,
        &spec.context_subdir,
        &spec.build_subdir_in_project(),
        &crate::build_cache::Exclusions::new(&spec.exclude)?,
    );
    {
        let ex = crate::build_cache::Exclusions::new(&spec.exclude)?;
        let (ctx, dst) = (context_path.clone(), input_dir.clone());
        let mut w = input
            .take()
            .context("a target's build input is made once")?;
        let (w, dropped) = tokio::task::spawn_blocking(move || {
            let r = crate::build_cache::materialize_input(&mut w, &ctx, &ex, &dst);
            (w, r)
        })
        .await
        .context("build input task")?;
        // Back in the caller's hands, so it is given back once the scratch is deleted.
        *input = Some(w);
        let dropped =
            dropped.with_context(|| format!("materialize build input for '{}'", spec.name))?;
        debug!(project = %project_id, target = %spec.name, dropped, "build input materialized");
    }
    // Where the build actually runs inside the context (detect + buildpack app_dir). The
    // input tree is host-built (symlinks recreated verbatim), so confine this too.
    let build_path = resolve_in_source(&input_dir, &spec.build_subdir, "source dir")
        .with_context(|| format!("target '{}'", spec.name))?
        .unwrap_or_else(|| input_dir.join(&spec.build_subdir));
    if !build_path.is_dir() {
        bail!(
            "source dir '{}' (within build context '{}') not found for target '{}'",
            spec.build_subdir,
            spec.context_subdir,
            spec.name
        );
    }
    let (toolchain_lang, lang_hint): (Option<String>, Option<String>) = if is_dockerfile {
        (Some("dockerfile".to_string()), None)
    } else {
        // Resolve the language: the explicit jkbase.toml hint, else a cheap host-side
        // sniff of the build subdir (the in-VM lifecycle does the authoritative detect).
        let l = detect_language(&build_path, spec.language.as_deref());
        (l.clone(), l)
    };
    let toolchain = deps
        .select_toolchain(spec.kind, toolchain_lang.as_deref())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no toolchain image for {}{} in {}",
                kind_name(spec.kind),
                toolchain_lang
                    .as_deref()
                    .map(|l| format!("/{l}"))
                    .unwrap_or_default(),
                deps.toolchain_dir.display()
            )
        })?;

    // Past this point `is_dockerfile` implies the dockerfile toolchain actually runs — the
    // public-any egress grant below is keyed on it.
    if is_dockerfile {
        dockerfile::ensure_toolchain(&toolchain, &deps.toolchain_dir)?;
    }

    // Per-target build key → reuse an identical earlier build instead of booting a VM.
    let reuse_start = std::time::Instant::now();
    let toolchain_digest = toolchain_builder_digest(&toolchain).await;
    let build_key = compute_build_key(
        spec,
        &toolchain,
        toolchain_digest.as_deref(),
        deps,
        &input_dir,
        digests,
        toolchain_lang.as_deref(),
    )
    .await;
    // Bound to the project's current generation (P0-BC-1): `None` (project gone, store error)
    // means no reuse and no record — this build neither reads nor feeds the cache.
    let cache = crate::build_cache::TargetCache::open(&deps.store, &deps.data_dir, project_id, &tag);
    if let Some(key) = build_key.as_deref()
        && !options.skip_reuse()
        && let Some(cache) = &cache
        && let Some((entry, entry_dir)) = cache.lookup(key)
    {
        // Charged to `writes` as it is written; every byte stays charged to the job, even when
        // the reuse fails partway and the target builds instead (its collection then has what
        // is left under the cap).
        let reused = {
            let (tag, config, spec) = (tag.clone(), config.clone(), spec.clone());
            let (w, reused) = tokio::task::spawn_blocking(move || {
                let mut w = writes;
                let r = reuse_artifact(&entry, &entry_dir, &tag, &config, &spec, &mut w);
                (w, r)
            })
            .await
            .context("build reuse task")?;
            writes = w;
            reused
        };
        match reused {
            Ok(()) => {
                // Bill the host work a reuse still costs (unpack + materialize + hash + verify),
                // at least a second: a deploy loop that hits the cache every time must still
                // converge on the build-minute gate rather than being free.
                let secs = reuse_start.elapsed().as_secs().max(1);
                let hour = (now() / 3600) * 3600;
                if let Err(e) = deps.store.add_build_usage(project_id, hour, secs) {
                    warn!(project = %project_id, target = %spec.name, error = %e,
                          "failed to record reuse usage");
                }
                info!(project = %project_id, target = %spec.name, key, "reused build (inputs unchanged)");
                let note = format!(
                    "{}: inputs unchanged since an earlier build (key {}…); reused its artifact, no build VM\n",
                    spec.name,
                    &key[..12]
                );
                return Ok(BuiltTarget {
                    log: Some(note.into_bytes()),
                    provenance: BuildProvenance {
                        cache_hit: true,
                        note: None,
                        cache_key: Some(key.to_string()),
                        duration_breakdown_ms: [("reuse".to_string(), reuse_start.elapsed().as_millis() as u64)]
                            .into_iter()
                            .collect(),
                        builder_digest: toolchain_digest.clone(),
                    },
                });
            }
            // A reuse that can't be applied (e.g. an artifact kind that no longer matches)
            // falls through to a normal build.
            Err(e) => warn!(project = %project_id, target = %spec.name, error = %format!("{e:#}"),
                            "build cache entry unusable; building"),
        }
    }

    // This target needs a build VM. Every build VM on a `--build-net` host runs networked, so
    // one whose build network was refused at boot (see `BuildNetwork::Refused`) fails here,
    // before it takes a cache lock or memory: the operator's reason to the log, a neutral
    // message to the tenant.
    if let BuildNetwork::Refused(reason) = &deps.net {
        return Err(refused_build_vm(project_id, &spec.name, reason));
    }

    // This target is going to build. If the ONLY difference from an earlier build is in the
    // hinted paths, say so — with the exact `exclude` line that would have made it a reuse.
    // (Computed only when there is something to hint; the digest memo means no file is re-read.)
    let hint_free_tree = if hints.is_empty() {
        None
    } else {
        let skip = crate::build_cache::Exclusions::new(
            &spec.exclude.iter().cloned().chain(hints.iter().cloned()).collect::<Vec<_>>(),
        )?;
        let (dir, memo) = (input_dir.clone(), digests.clone());
        tokio::task::spawn_blocking(move || {
            crate::build_cache::tree_digest_skipping(&dir, Some(&skip), &memo)
        })
        .await
        .context("hint digest task")?
        .ok()
    };
    let note = hint_free_tree
        .as_deref()
        .filter(|hf| build_key.is_some() && cache.as_ref().is_some_and(|c| c.would_have_reused(hf)))
        .map(|_| {
            format!(
                "this rebuild came only from paths this target may not build from ({}) — add \
                 `exclude = [{}]` under [{}.{}] to reuse the build when only those change",
                hints.join(", "),
                hints.iter().map(|p| format!("\"{p}\"")).collect::<Vec<_>>().join(", "),
                config_section(spec.kind),
                spec.name,
            )
        });

    // Mid-fan-out quota circuit breaker: the pre-build 402 gate checks only at
    // intake, but a build fans out one metered VM per target, so a many-target
    // manifest could otherwise overrun the cap by the target count (threat-model
    // P1-4).
    //
    // The breaker trips at cap + BUILD_QUOTA_OVERDRAFT_SECS, not at the cap itself: a
    // deploy admitted by the intake gate is allowed to FINISH. Tripping at the cap
    // billed the targets that had already built and then activated nothing — the
    // tenant paid for a deploy they never got, and the failure looked like a build
    // error rather than a quota one. The overdraft is bounded, so a crafted 64-target
    // manifest still can't ride one overrun into hours of compute.
    if let Some((used, cap)) = build_quota_state(deps, project_id)
        && build_quota_tripped(used, cap)
    {
        bail!(
            "build-minute quota exhausted ({used}/{cap} build-seconds this month, \
             including a {BUILD_QUOTA_OVERDRAFT_SECS}s overdraft for the in-flight build)"
        );
    }

    let source_img = workspace.join(format!("{tag}.source.img"));
    let output_img = workspace.join(format!("{tag}.output.img"));

    // The RO source image's size, so its disk is reserved BEFORE it is written (it is only
    // written once this target is admitted, below).
    let source_size_bytes = {
        let dir = input_dir.clone();
        tokio::task::spawn_blocking(move || ro_ext4_size_bytes(&dir, SOURCE_IMAGE_HEADROOM_MIB))
            .await
            .context("source image sizing task")?
            .with_context(|| format!("size the source image for '{}'", spec.name))?
    };

    // The VM id names the jailer chroot (`<chroot_base>/<exec>/<vm_id>/root`) and the cgroup
    // leaf. Its length no longer has to fit the API socket path into sun_path — the host
    // reaches that socket through `jkbase_orch::uds::UdsAddr`, which works at any depth — but
    // it stays short and sanitized: it lands in paths and the jailer caps `--id` at 64 chars.
    let kind_char = match spec.kind {
        TargetKind::Function => 'f',
        TargetKind::Server => 's',
        TargetKind::Static => 't',
    };
    let short_name: String = sanitize(&spec.name).chars().take(16).collect();
    let vm_id = format!("b{build_id}-{kind_char}-{short_name}");
    let runtime_dir = workspace.join("run");
    // The VM's console log: guest-filled (up to `console_log_max_bytes`, reserved with the VM)
    // and throwaway like the drives.
    scratch.add(runtime_dir.join(format!("{vm_id}.console.log")));

    // The persistent cache (the `vde` drive): the language's warm cache, or a Dockerfile
    // target's layer cache. Its guard is held across the whole target build and the cache's
    // promotion (see `warm_cache::provision`).
    let seal_captured = is_seal_captured_toolchain(&toolchain);
    let cache_request = dockerfile::cache_request(
        deps.cache_size_bytes,
        is_dockerfile,
        &tag,
        toolchain_lang.as_deref(),
        seal_captured,
        toolchain_digest.as_deref(),
        options.no_cache,
    );
    let (_cache_guard, attached_cache) =
        warm_cache::provision(deps, project_id, cache_request).await;
    let cache_drive = attached_cache.as_ref().map(|c| c.image.clone());

    // Size the VM, check its build disk against the slot it runs in, and reserve its memory
    // from the host-wide budget, fairly per tenant (`admission`). The memory is returned as
    // soon as the VM exits, on every path.
    let admission::Admitted {
        vm,
        mem: mem_reservation,
        capture_room,
    } = admission::admit(
        deps,
        project_id,
        &spec.name,
        scratch.slot_bytes(),
        &admission::Drives {
            scratch_bytes: scratch_size_bytes,
            output_bytes: output_size_bytes,
            source_bytes: source_size_bytes,
            console_log_bytes: deps.console_log_max_bytes,
            cache: cache_drive.as_deref(),
            seal_captured,
        },
    )
    .await?;
    let size = vm.size;

    // RO source drive built from the CONTEXT subdir in userspace — no mount (P0-3), at the
    // size just reserved. With a wider context this mounts the whole context (e.g. a
    // workspace root) so sibling path-deps are present; the build still runs in
    // `build_subdir` within it.
    {
        let (dir, img) = (input_dir.clone(), source_img.clone());
        tokio::task::spawn_blocking(move || build_ro_ext4_sized(&dir, &img, source_size_bytes))
            .await
            .context("source image task")?
            .with_context(|| format!("build source image for '{}'", spec.name))?;
    }

    // Lease an isolated TAP when a build network is configured, so this VM can
    // fetch deps through the egress proxy during FETCH and is sealed for COMPILE. The seal
    // returns the lease once the TAP is gone; the exit path below returns it otherwise.
    let lease = match &deps.net {
        BuildNetwork::On(net) => Some(
            net.acquire(is_dockerfile)
                .await
                .context("acquire build network")?,
        ),
        BuildNetwork::Offline => None,
        // Already refused above, before the cache lock and memory; kept fail-closed.
        BuildNetwork::Refused(reason) => {
            return Err(refused_build_vm(project_id, &spec.name, reason));
        }
    };
    let (tap_device, guest_mac, guest_ip, gateway_ip, egress_proxy, seal, lease) =
        match (deps.net.pool(), lease) {
            (Some(net), Some(l)) => {
                let (tap, mac, ip) = (l.tap.clone(), l.mac.clone(), l.guest_ip.clone());
                let shared = SharedLease::new(l);
                (
                    Some(tap),
                    Some(mac),
                    Some(ip),
                    Some(net.gateway.clone()),
                    Some(net.proxy_url_for(is_dockerfile)),
                    Some(shared.seal()),
                    Some(shared),
                )
            }
            _ => (None, None, None, None, None, None, None),
        };

    let cfg = BuildVmConfig {
        jailer_bin: deps.jailer_bin.clone(),
        firecracker_bin: deps.firecracker_bin.clone(),
        kernel_path: deps.kernel_path.clone(),
        // Clone the path (cheap) so the success path can hash the toolchain image for
        // `builder_digest` provenance after the VM has consumed the config.
        toolchain_rootfs: toolchain.clone(),
        source_drive: source_img.clone(),
        scratch_size_bytes,
        output_drive: output_img.clone(),
        output_size_bytes,
        cache_drive: cache_drive.clone(),
        persist_cache_from_seal: seal_captured,
        cache_capture_room: capture_room,
        vcpu_count: vm.vcpu_count,
        mem_size_mib: size.mem_size_mib,
        vsock_cid: None,
        timeout: vm.timeout,
        chroot_base: deps.chroot_base.clone(),
        cgroup_mount: deps.cgroup_mount.clone(),
        uid: deps.uid,
        gid: deps.gid,
        parent_cgroup: deps.parent_cgroup.clone(),
        cgroup_pids_max: deps.cgroup_pids_max,
        cgroup_mem_max_bytes: size.cgroup_mem_max_bytes,
        cgroup_cpu_max: vm.cgroup_cpu_max,
        // RLIMIT_FSIZE is process-wide on Firecracker, so it must cover the
        // LARGEST RW backing file it writes — the scratch drive, not just output
        // (a 64 MiB cap with a 256 MiB scratch SIGXFSZ-kills any real build that
        // writes past 64 MiB of scratch). The artifact size is already bounded by
        // the fixed output-drive size; the attached cache image's own length must be
        // covered too (16 GiB for a Dockerfile layer cache).
        fsize_limit_bytes: Some(
            scratch_size_bytes
                .max(output_size_bytes)
                .max(attached_cache.as_ref().map_or(0, |c| c.logical_bytes)),
        ),
        console_log_max_bytes: deps.console_log_max_bytes,
        seccomp_filter: None,
        netns: None,
        tap_device,
        guest_mac,
        guest_ip,
        gateway_ip,
        egress_proxy,
        lang_hint,
        // Layered: the in-VM exporter emits the app erofs layer + index.json; the
        // host collection arm (below) dumps + sha256-verifies it. The runtime
        // overlays it on the shared base/runtime layers (or, for a dockerfile build,
        // runs the single self-contained app layer with no base/runtime). A static
        // target ignores this — its lifecycle path always packs a flat
        // `/out/static.tar.gz`.
        export_layered: true,
        // Function targets run the in-VM function-builder (→ /out/function.wasm) and
        // static targets run the buildpack pipeline → /out/static.tar.gz; both ignore
        // the server export mode above. The two kind flags are mutually exclusive.
        build_function: matches!(spec.kind, TargetKind::Function),
        build_static: matches!(spec.kind, TargetKind::Static),
        builder_hint: dockerfile::builder_hint(is_dockerfile),
        dockerfile: spec.dockerfile.clone(),
        // The subdir WITHIN the mounted context where detect/build run. `"."` (context
        // unset) keeps the buildpack's app_dir at the context root — today's behaviour.
        // The `dockerfile` path above stays relative to THIS subdir (= app_dir).
        build_subdir: Some(spec.build_subdir.clone()),
        fetch_deadline: deps.fetch_deadline,
        seal,
    };

    let exit = BuildVm::run_returning_cache(&vm_id, &cfg, &runtime_dir).await;
    // The VM has exited (or never booted): its memory is free for the next build now, not
    // after this target's post-run collection.
    drop(mem_reservation);
    // Always return the network lease (revoke its grant, delete TAP, free slot), even on
    // error — unless the seal already did.
    if let Some(l) = lease {
        l.release().await;
    }
    // Promote (or drop) the cache the VM handed back — failed runs included, as before — still
    // under the per-cache guard and, P0-BC-2, inside this deploy-lock-holding job (`lock`).
    // A layer cache the storage quota kept from persisting says so in the build record.
    let cache_note = match &attached_cache {
        Some(attached) => {
            warm_cache::finish(deps, project_id, attached, exit.cache, lock, job.staged()).await
        }
        None => None,
    };
    let run = exit
        .result
        .with_context(|| format!("run build VM for '{}'", spec.name))?;

    // Meter on exit BEFORE any outcome bail — even timed-out/crashed builds held
    // resources (anti-mining, threat-model P1-4).
    //
    // Billed on the VM's WALL time, NOT its CPU time. The cgroup runs at
    // `cpu.max = 400%` over `vcpu_count: 4`, so CPU-second billing charged up to 4
    // quota-seconds per wall-second — every parallel build (npm/Vite/cargo/go all
    // parallelize by default) paid a ~3.5x multiplier against a cap the CLI and the
    // quota API both call "build-MINUTES". The unit now means what it says.
    //
    // Anti-mining is unweakened: a miner has to HOLD the VM for the compute it
    // steals, and wall-clock bills exactly that. The real containment is the per-build
    // wall ceiling (900 s default, admin-set up to 3600 s), `cpu.max` throttling, and
    // `max_concurrent`. CPU-time billing never distinguished a miner from a legitimate `cargo build --release`
    // (both saturate 4 vCPUs) — it only taxed tenants for using the cores we gave
    // them. `wall` starts before drive staging + boot, so idle/sub-tick builds still
    // bill ≥1 s and cannot escape the meter.
    let build_secs = billable_build_secs(run.wall);
    if build_secs > 0 {
        let hour = (now() / 3600) * 3600;
        if let Err(e) = deps.store.add_build_usage(project_id, hour, build_secs) {
            warn!(project = %project_id, target = %spec.name, error = %e,
                  "failed to record build-minute usage");
        }
    }
    // CPU is no longer billed, but keep it observable: a build whose CPU-seconds far
    // exceed its wall time is a parallelism signal, and one with near-zero CPU over a
    // long wall is stalled (usually on the fetch phase).
    debug!(
        project = %project_id, target = %spec.name, build_secs,
        cpu_secs = run.cpu_usec.map(|u| u.div_ceil(1_000_000)).unwrap_or(0),
        "build VM metered"
    );
    warn_if_build_quota_low(deps, project_id, &spec.name);
    let outcome = run.outcome;

    // Best-effort: the log tail is useful even when the build failed.
    let log_tail = build_output::read_capped(&output_img, "/build.log", TARGET_LOG_CAP)
        .ok()
        .flatten();
    let log_str = || {
        log_tail
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default()
    };

    match outcome {
        BuildOutcome::Completed => {}
        BuildOutcome::TimedOut => {
            bail!(
                "build timed out after {}s\n{}",
                deps.timeout.as_secs(),
                log_str()
            )
        }
        BuildOutcome::Crashed { code, signal } => {
            // Firecracker's RLIMIT_FSIZE is process-wide: a guest write past the
            // scratch/output budget SIGXFSZ-kills the VM (signal 25 on Linux). Give
            // the tenant an actionable "ran out of build space" instead of an opaque
            // crash that reads like an OOM/panic.
            const SIGXFSZ: i32 = 25;
            if signal == Some(SIGXFSZ) {
                let gib = |b: u64| format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64);
                let hint = dockerfile::disk_budget_hint(is_dockerfile);
                bail!(
                    "build exceeded its disk budget (scratch {} / output {}){}\n{}",
                    gib(scratch_size_bytes),
                    gib(output_size_bytes),
                    hint,
                    log_str()
                );
            }
            bail!(
                "build VM crashed (code={code:?}, signal={signal:?}) — likely cgroup OOM-kill or panic\n{}",
                log_str()
            )
        }
    }

    let status = build_output::read_status(&output_img)?;
    if status != Some(0) {
        // jkbuild records the guest's OOM-kill count; a failure with kills is an OOM, named
        // as one (with the VM's size) rather than a bare exit status. Absent on toolchain
        // images baked before jkbuild wrote it — then the plain message stands.
        let oom_kills = build_output::read_small(&output_img, "/oom_kills", 32)
            .ok()
            .flatten()
            .and_then(|b| crate::build_sizing::parse_oom_kills(&b))
            .filter(|&n| n > 0);
        if let Some(kills) = oom_kills {
            bail!(crate::build_sizing::oom_failure(
                size.mem_size_mib,
                kills,
                &log_str()
            ));
        }
        bail!("build script exited with status {status:?}\n{}", log_str());
    }

    // Read the artifact back, every host write charged to `writes` BEFORE it is made. What
    // collection wrote — the artifact, or the part of one a failed collection left — stays
    // charged to the job until its trees are gone.
    let collected = {
        let mut w = writes;
        let (img, tag, config, spec) = (output_img.clone(), tag.clone(), config.clone(), spec.clone());
        let (lang, agent_bin) = (toolchain_lang.clone(), deps.agent_bin.clone());
        tokio::task::spawn_blocking(move || {
            collect_artifact(&img, &tag, &config, &spec, lang.as_deref(), agent_bin.as_deref(), &mut w)
        })
        .await
        .context("artifact collection task")??
    };
    let cached = Some(collected.cached);

    // Record the artifact under its build key for the next deploy — only while this is still
    // the incarnation the cache was opened for, under the deploy lock. Best-effort: a cache
    // write failure never fails a build that succeeded.
    if let (Some(key), Some((artifact, files)), Some(cache)) = (build_key.as_deref(), cached, &cache)
        && cache.may_record(&deps.store, project_id, lock)
    {
        let files: Vec<(&str, &Path)> = files.iter().map(|(n, p)| (*n, p.as_path())).collect();
        if let Err(e) = cache.store(key, artifact, &files, build_id, hint_free_tree.clone()) {
            warn!(project = %project_id, target = %spec.name, error = %format!("{e:#}"),
                  "could not record build in the build cache");
        }
    }

    // Fold provenance into the target record: the exporter's cache outcome/timings
    // (best-effort — defaults until the in-VM cache keying lands) and the sha256 of
    // the toolchain image this target built with. Provenance must never fail a build
    // that otherwise succeeded, so a digest error degrades to None.
    let meta = read_cache_meta(&output_img);
    let provenance = BuildProvenance {
        // A VM build is never a reuse; the key is the host's (what the next deploy matches).
        cache_hit: false,
        note: [note, cache_note]
            .into_iter()
            .flatten()
            .reduce(|a, b| format!("{a}; {b}")),
        cache_key: build_key.or(meta.cache_key),
        duration_breakdown_ms: meta.phases_ms,
        builder_digest: toolchain_digest,
    };

    Ok(BuiltTarget {
        log: log_tail,
        provenance,
    })
}

