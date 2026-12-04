//! A build VM's admission to the host, just before it boots: its size (host default, or the
//! project's admin-granted build memory, timeout and vCPUs), then its build DISK and MEMORY,
//! each reserved from a host-wide budget admitted fairly per TENANT (so one tenant's backlog
//! can't stall everyone's builds, nor one tenant's builds fill the host disk). Every build kind
//! (language, Rust, Dockerfile, function, static) passes through here.
//!
//! Called AFTER the per-language cache lock (a target queued on that lock holds nothing, and
//! the attached cache's real size is known) and BEFORE the source image is written and the
//! network lease taken (a target queued here has written nothing guest-sized and holds no
//! TAP). Disk is reserved first: its can-never-fit refusal is immediate, so a doomed build
//! never sits in the memory queue first.
//!
//! The disk reservation covers every host write the VM's target can make: its drives, its
//! source image, its console log, the capture allowance, and a collection allowance (artifacts
//! copied out of the output image, charged by `workspace::TargetWrites`). It is held until those
//! files are deleted (`host_writes::TargetScratch`); the collection allowance is split off when
//! collection starts, and what collection writes is held by the job until its trees are gone.

use super::BuildDeps;
use crate::build_disk_budget::{BuildDiskBudget, DiskHolder, DiskReservation};
use crate::build_mem_budget::MemReservation;
use crate::build_sizing::ProjectBuildVm;
use crate::fair_admission::Group;
use anyhow::{Context, Result};
use jkbase_orch::build_vm::CaptureRoom;
use std::path::Path;
use std::sync::Arc;
use tracing::warn;

/// The drives a build VM will be given.
pub(super) struct Drives<'a> {
    pub scratch_bytes: u64,
    pub output_bytes: u64,
    /// The RO source image's logical size: written by the host from the build input just
    /// after admission, kept until the target is done.
    pub source_bytes: u64,
    /// The attached warm-cache image, if any: guest-fillable to its logical size.
    pub cache: Option<&'a Path>,
    /// The cache persists by a seal-time copy, which needs its own allowance.
    pub seal_captured: bool,
    /// The console log's ceiling: the guest fills it, in the job's workspace.
    pub console_log_bytes: u64,
}

/// What one build VM reserves, and the allowances inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DiskNeed {
    pub total: u64,
    /// For the seal-time cache capture (the cache's logical size, when captured).
    pub capture_allowance: u64,
    /// For collection: every host write out of the output image together (the output drive's
    /// logical size, all an artifact can be).
    pub collect_allowance: u64,
}

/// What an admitted build VM holds. Both reservations release on drop (RAII: an error, a
/// cancelled deploy or a panic returns them too).
pub(super) struct Admitted {
    pub vm: ProjectBuildVm,
    /// Free once the VM exits.
    pub mem: MemReservation,
    /// Held by the target's `TargetScratch` until its files are deleted.
    pub disk: DiskReservation,
    pub need: DiskNeed,
    /// The capture's bound, for a cache captured at the seal.
    pub capture_room: Option<CaptureRoom>,
}

/// The disk one build VM reserves (module docs): every drive at logical size (scratch, output,
/// source, cache), the cache's logical size again when it is captured at the seal (the copy
/// writes up to its allocated size), the output drive's size again for collection, and the
/// console log's ceiling.
/// Overflow refuses the build.
pub(super) fn disk_need(drives: &Drives<'_>, cache_bytes: u64) -> Result<DiskNeed> {
    let capture_allowance = if drives.seal_captured && drives.cache.is_some() {
        cache_bytes
    } else {
        0
    };
    let collect_allowance = drives.output_bytes;
    let total = [
        drives.scratch_bytes,
        drives.output_bytes,
        drives.source_bytes,
        cache_bytes,
        capture_allowance,
        collect_allowance,
        // The log, and a block each of rounding for its tail and its truncation marker.
        drives.console_log_bytes,
        2 * super::workspace::BLOCK,
    ]
    .into_iter()
    .try_fold(0u64, u64::checked_add)
    .context("this build VM's drives are too large to account for")?;
    Ok(DiskNeed {
        total,
        capture_allowance,
        collect_allowance,
    })
}

/// The seal-time capture's bound: its reserved allowance, and the host's headroom read from
/// the disk budget at the seal. `None` when the cache isn't captured.
pub(super) fn capture_room(
    budget: &Arc<BuildDiskBudget>,
    drives: &Drives<'_>,
    need: &DiskNeed,
) -> Option<CaptureRoom> {
    (drives.seal_captured && drives.cache.is_some()).then(|| {
        let budget = budget.clone();
        CaptureRoom {
            allowance_bytes: need.capture_allowance,
            headroom: Arc::new(move || budget.capture_headroom().map_err(anyhow::Error::from)),
        }
    })
}

/// The fairness key of `project_id`'s builds: the owning tenant, so many projects of one tenant
/// count as one. A project with no owner is its own key (namespaced, so it can never alias a
/// tenant id). An unreadable project FAILS the build rather than falling back to a per-project
/// key, which would hand a many-project tenant one fair slot per project for as long as the
/// store errs.
pub(super) fn tenant_key(deps: &BuildDeps, project_id: &str) -> Result<String> {
    let project = deps
        .store
        .get_project(project_id)
        .with_context(|| format!("read project '{project_id}' for its build turn"))?;
    Ok(match project.and_then(|p| p.tenant_id) {
        Some(tenant) => format!("tenant:{tenant}"),
        None => format!("project:{project_id}"),
    })
}

/// Size the build VM of `target` and reserve its disk and memory (see the module docs). `job`
/// is its job's files group: those stay held while it waits (`build_disk_budget`).
pub(super) async fn admit(
    deps: &BuildDeps,
    project_id: &str,
    target: &str,
    job: Group,
    drives: &Drives<'_>,
) -> Result<Admitted> {
    // A store read error falls back to the defaults — never larger or longer than intended.
    let quota = match deps.store.get_quota(project_id) {
        Ok(q) => Some(q),
        Err(e) => {
            warn!(project = %project_id, target, error = %e,
                  "could not read build quota; using the default build VM size");
            None
        }
    };
    let vm = crate::build_sizing::for_project(
        &crate::build_sizing::BuildVmDefaults {
            mem_size_mib: deps.mem_size_mib,
            cgroup_mem_max_bytes: deps.cgroup_mem_max_bytes,
            timeout: deps.timeout,
            vcpu_count: deps.vcpu_count,
            cgroup_cpu_max: &deps.cgroup_cpu_max,
        },
        quota.as_ref(),
    );
    let tenant_key = tenant_key(deps, project_id)?;

    // The cache image's own length, not the configured size: that is what its guest can fill.
    // Unreadable fails the target (fail closed) rather than reserving nothing for it.
    let cache_bytes = match drives.cache {
        Some(image) => std::fs::symlink_metadata(image)
            .context("read the build cache drive's size")?
            .len(),
        None => 0,
    };
    let need = disk_need(drives, cache_bytes)?;
    let disk = deps
        .disk_budget
        .reserve(&tenant_key, DiskHolder::BuildVm(Some(job)), need.total)
        .await
        .with_context(|| format!("reserve build disk for '{target}'"))?;
    let mem = deps
        .mem_budget
        .reserve(&tenant_key, vm.size.reserve_mib())
        .await
        .with_context(|| format!("reserve build memory for '{target}'"))?;

    Ok(Admitted {
        vm,
        mem,
        disk,
        need,
        capture_room: capture_room(&deps.disk_budget, drives, &need),
    })
}
