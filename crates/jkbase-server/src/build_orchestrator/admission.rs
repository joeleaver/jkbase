//! A build VM's admission to the host, just before it boots: its size (host default, or the
//! project's admin-granted build memory, timeout and vCPUs), then its build DISK and MEMORY,
//! each reserved from a host-wide budget admitted fairly per TENANT (so one tenant's backlog
//! can't stall everyone's builds, nor one tenant's builds fill the host disk). Every build kind
//! (language, Rust, Dockerfile, function, static) passes through here.
//!
//! Called AFTER the per-language cache lock (a target queued on that lock holds nothing, and
//! the attached cache's real size is known) and BEFORE the network lease (a target queued here
//! holds no TAP). Disk is reserved first: its can-never-fit refusal is immediate, so a doomed
//! build never sits in the memory queue first.

use super::BuildDeps;
use crate::build_disk_budget::{DiskReservation, vm_disk_need};
use crate::build_mem_budget::MemReservation;
use crate::build_sizing::ProjectBuildVm;
use anyhow::{Context, Result};
use jkbase_orch::build_vm::CaptureRoom;
use std::path::Path;
use tracing::warn;

/// The RW drives a build VM will be given.
pub(super) struct Drives<'a> {
    pub scratch_bytes: u64,
    pub output_bytes: u64,
    /// The attached warm-cache image, if any: guest-fillable to its logical size.
    pub cache: Option<&'a Path>,
    /// The cache persists by a seal-time copy, which needs its own allowance.
    pub seal_captured: bool,
}

/// What an admitted build VM holds. Both reservations release on drop (RAII: an error, a
/// cancelled deploy or a panic returns them too).
pub(super) struct Admitted {
    pub vm: ProjectBuildVm,
    /// Free once the VM exits.
    pub mem: MemReservation,
    /// Held until the target is done: after the VM exits its output image is still read
    /// (and copied out of) during collection.
    pub disk: DiskReservation,
    /// The capture's bound, for a cache captured at the seal.
    pub capture_room: Option<CaptureRoom>,
}

/// The disk one build VM reserves, and its capture allowance: every RW drive at logical size,
/// plus the cache's logical size again when it is captured at the seal (the copy writes up to
/// its allocated size). Overflow refuses the build.
pub(super) fn disk_need(drives: &Drives<'_>, cache_bytes: u64) -> Result<(u64, u64)> {
    let allowance = if drives.seal_captured && drives.cache.is_some() {
        cache_bytes
    } else {
        0
    };
    let need = vm_disk_need(
        drives.scratch_bytes,
        drives.output_bytes,
        cache_bytes,
        allowance,
    )
    .context("this build VM's drives are too large to account for")?;
    Ok((need, allowance))
}

/// Size the build VM of `target` and reserve its disk and memory (see the module docs).
pub(super) async fn admit(
    deps: &BuildDeps,
    project_id: &str,
    target: &str,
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
    // The fairness key: the owning tenant, so many projects of one tenant count as one. A
    // project with no owner is its own key (namespaced, so it can never alias a tenant id). An
    // unreadable project FAILS the target rather than falling back to a per-project key, which
    // would hand a many-project tenant one fair slot per project for as long as the store errs.
    let project = deps
        .store
        .get_project(project_id)
        .with_context(|| format!("read project '{project_id}' for its build turn"))?;
    let tenant_key = match project.and_then(|p| p.tenant_id) {
        Some(tenant) => format!("tenant:{tenant}"),
        None => format!("project:{project_id}"),
    };

    // The cache image's own length, not the configured size: that is what its guest can fill.
    // Unreadable fails the target (fail closed) rather than reserving nothing for it.
    let cache_bytes = match drives.cache {
        Some(image) => std::fs::symlink_metadata(image)
            .context("read the build cache drive's size")?
            .len(),
        None => 0,
    };
    let (need, allowance) = disk_need(drives, cache_bytes)?;
    let disk = deps
        .disk_budget
        .reserve(&tenant_key, need)
        .await
        .with_context(|| format!("reserve build disk for '{target}'"))?;
    let mem = deps
        .mem_budget
        .reserve(&tenant_key, vm.size.reserve_mib())
        .await
        .with_context(|| format!("reserve build memory for '{target}'"))?;

    let capture_room = (drives.seal_captured && drives.cache.is_some()).then(|| {
        let budget = deps.disk_budget.clone();
        CaptureRoom {
            allowance_bytes: allowance,
            headroom: Box::new(move || budget.capture_headroom().map_err(anyhow::Error::from)),
        }
    });
    Ok(Admitted {
        vm,
        mem,
        disk,
        capture_room,
    })
}
