//! Server-side build orchestration: the per-target fan-out above jkbase-orch's
//! `BuildVm` primitive (design §4/§12).
//!
//! `POST /build` (jkbase-control) hands us an uploaded source tarball via the
//! `build_callback`. We unpack it, read `jkbase.toml`, assemble the non-build
//! artifacts (route/site/domain/schedule sidecars + static site content), then
//! fan out **one ephemeral jailed build VM per server and per function**, each
//! with its own content-addressed toolchain image, building in parallel. Each VM
//! emits its artifact to a write-only output drive that we read back WITHOUT
//! mounting (debugfs; threat-model P0-3). On success we return the fully-
//! assembled artifact directory for jkbase-control's unchanged deploy tail —
//! **atomically**: any target's failure fails the whole build and nothing is
//! activated, matching `do_deploy`'s atomic symlink swap.
//!
//! ## Output-drive contract (what a build VM writes to `/out`)
//! - `/out/status`     — the build's exit code (the build-runner writes this).
//! - `/out/build.log`  — captured build log.
//! - function target → `/out/function.wasm`.
//! - server target   → `/out/rootfs.tar.gz` (+ optional `/out/manifest.json`
//!   carrying build-derived `cmd`/`env`/`working_dir`).
//!
//! The toolchain image is generic (it runs the source's build); only these
//! output names are contract. Richer toolchains (CNB for servers,
//! cargo-component for functions) are B2 and keep this contract unchanged.

//!
//! ## Module map
//! - [`run`] — the `build_callback` body: unpack, validate, assemble, fan out, collect.
//! - [`vm_build`] — one target in its own jailed build VM, metered, and its artifact collected.
//! - [`admission`] — sizing a build VM and reserving its disk and memory from the host budgets.
//! - [`workspace`] — the job's host trees (workspace + staged deployment): every write into
//!   them charged to a build-disk reservation first, held until the trees are gone.
//! - [`host_writes`] — a target's throwaway files, deleted before its build VM's disk
//!   reservation is released.
//! - [`dockerfile`] — what is specific to `builder = "dockerfile"`: drive sizing, the
//!   toolchain requirement, the warm-cache opt-out, the boot hint, and the per-lease
//!   public-any egress grant.
//! - [`net`] — the isolated build network: the TAP slot pool, firewall checks, L2 source guard.
//! - [`lease`] — one VM's slot lease and the seal, which returns the lease as soon as the
//!   network is gone. [`net_host`] is the seam its host commands run through.
//! - [`warm_cache`] — the per-`(project,language)` persistent cache drive: attach, lineage
//!   (`.meta`: project generation + age), promotion, and the age sweep.
//! - [`toolchain`] — toolchain-image selection, the host-side language sniff, its digest.
//! - [`reuse`] — per-target build keys, build-cache reuse, and build provenance.
//! - [`collect`] — reading a finished build's output drive into the staged deployment.
//! - [`manifest`] — intake validation of the tenant-controlled `jkbase.toml` and its paths.
//! - [`targets`] — enumerating the per-target build work, and target names/tags.
//! - [`assemble`] — non-build artifacts: config sidecars and committed site content.
//! - [`progress`] — build-record progress persisted for the API.
//! - [`quota`] — the mid-fan-out build-minute breaker.
//! - [`host_setup`] — boot-time staging, cgroup provisioning, and reconciliation.

mod admission;
mod assemble;
mod build_cache;
pub mod build_disk_budget;
pub mod build_mem_budget;
pub mod build_sizing;
mod collect;
mod compile_cache;
mod dockerfile;
mod fair_admission;
mod host_setup;
mod host_writes;
mod job_need;
pub mod lease;
mod manifest;
mod net;
pub mod net_host;
mod outcome;
mod progress;
mod quota;
mod reuse;
mod run;
mod target_caches;
mod targets;
mod toolchain;
mod vm_build;
mod warm_cache;
pub(crate) mod workspace;

// Without the tests here, only what the server's on-box ones take of it is used.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod onbox;
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(unused_imports))]
mod test_prelude;
#[cfg(test)]
mod tests;

pub use host_setup::{provision_cgroup, reconcile_on_boot, stage_kernel};
pub use net::{BuildNet, BuildNetwork, gate_on_socket_destroy};
pub use run::run_project_build;
pub use warm_cache::CacheLocks;
pub use warm_cache::ProjectLayerCaches;
pub use warm_cache::spawn_sweeper as spawn_cache_sweeper;

use jkbase_control::store::Store;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Immutable per-server build configuration, built once at startup and shared by
/// every build job. Paths hard-linked into the jail (kernel, toolchain images,
/// source images) MUST live on the same filesystem as `data_dir` and be
/// world-readable; the orchestrator and `build_ro_ext4_from_dir` guarantee perms.
pub struct BuildDeps {
    pub jailer_bin: PathBuf,
    pub firecracker_bin: PathBuf,
    /// Kernel staged onto the data-dir filesystem (same-fs hard-link + 0o444).
    pub kernel_path: PathBuf,
    pub data_dir: PathBuf,
    /// `{data_dir}/hosting` — deploy artifacts; staging output lands here so the
    /// activate step's rename into `deployments/v{N}` is a same-fs move.
    pub deploy_dir: PathBuf,
    /// Directory of content-addressed toolchain images (`default.ext4`, or
    /// per-language `{language}.ext4` / per-kind `{function,server}.ext4`).
    pub toolchain_dir: PathBuf,
    pub store: Store,
    // -- containment / tuning --
    pub chroot_base: PathBuf,
    pub cgroup_mount: PathBuf,
    pub parent_cgroup: String,
    pub uid: u32,
    pub gid: u32,
    /// DEFAULT build-VM wall-clock cap; a project's admin-set `QuotaLimits::build_timeout_secs`
    /// replaces it (see [`crate::build_sizing`]).
    pub timeout: Duration,
    /// DEFAULT build-VM vCPUs, set with `cgroup_cpu_max`; a project's admin-set
    /// `QuotaLimits::build_vcpus` replaces both together.
    pub vcpu_count: u32,
    /// DEFAULT build-VM guest RAM; a project's admin-granted `QuotaLimits::build_mem_mib`
    /// replaces it (see [`crate::build_sizing`]).
    pub mem_size_mib: u32,
    pub cgroup_pids_max: u32,
    /// DEFAULT build-VM cgroup `memory.max`. Its headroom over `mem_size_mib` is kept for a
    /// project with a build-memory override.
    pub cgroup_mem_max_bytes: u64,
    pub cgroup_cpu_max: String,
    pub scratch_size_bytes: u64,
    pub output_size_bytes: u64,
    pub console_log_max_bytes: u64,
    /// Max build VMs one build job runs at once (its targets fan out under this; fewer when
    /// its disk admission is scaled down to what fits: `job_need`). Per JOB, not per host —
    /// the host-wide bounds are `mem_budget` and `disk_budget`.
    pub max_concurrent: usize,
    /// Host-wide guest-RAM budget every build VM of every job reserves from before booting.
    pub mem_budget: Arc<crate::build_mem_budget::BuildMemBudget>,
    /// Host-wide build-disk budget every build JOB takes its whole worst case from, once, before
    /// its first write (`job_need`: its files and its build VMs' slots); also bounds the
    /// seal-time cache capture.
    pub disk_budget: Arc<crate::build_disk_budget::BuildDiskBudget>,
    /// Isolated build network for dependency fetches, offline, or refused (every build VM fails).
    pub net: BuildNetwork,
    /// Max time the FETCH phase may hold the network before the host force-seals.
    pub fetch_deadline: Duration,
    /// Per-`(project,language)` locks serializing the shared warm-cache image:
    /// `build_vm` MOVES the single image into the jail and hands one back, which is then
    /// promoted, so two concurrent same-key targets (or a target and the cache sweep)
    /// would race the path and its `.meta`. Entries created lazily; bounded by
    /// project×language cardinality (never evicted). The `LogShipper::project_lock`
    /// pattern.
    pub cache_locks: Arc<CacheLocks>,
    /// Sparse logical size of a per-`(project,language)` build cache image (`vde`);
    /// grows on demand, billed by ACTUAL blocks against the project storage quota. A build's
    /// admission counts its cache at this size, so a longer image is dropped at attach.
    pub cache_size_bytes: u64,
    /// The in-VM agent binary (musl, runs on the host too). Used to AOT-precompile a
    /// built function `.wasm` → sibling `.cwasm` (`--precompile`) so the runtime VM
    /// deserializes at boot instead of recompiling the multi-MB JS component. `None`
    /// disables it (the agent falls back to compiling the `.wasm`).
    pub agent_bin: Option<PathBuf>,
}

/// Build the `build_callback` closure for `AppState` from shared deps. Mirrors
/// the server's `deploy_callback`: control owns the funnel, this owns the orch.
pub fn build_callback(deps: Arc<BuildDeps>) -> jkbase_control::api::BuildCallback {
    Arc::new(move |ctx: jkbase_control::api::BuildContext| {
        let deps = deps.clone();
        Box::pin(async move {
            run_project_build(
                ctx.project_id,
                ctx.build_id,
                ctx.source_tar_gz,
                ctx.options,
                deps,
                ctx.lock,
            )
            .await
        })
    })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// CI timing trial.
