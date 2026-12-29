//! A build job's worst-case host disk, computed before its first write so the job takes it in
//! ONE admission (`build_disk_budget`'s module docs: no hold-and-wait). Everything here is read
//! from the upload in memory (`workspace::unpack::survey`), its manifest, and the host's drive
//! sizes; nothing is written.
//!
//! **The job's own files** (`files`, held until its trees are gone):
//!
//! ```text
//! files = U + P·(K + 2·BLOCK) + Σ sidecars + FIXED + Σ_targets out_t
//! ```
//!
//! - `U`: what unpacking the upload charges, exactly (the survey; refused past the project's
//!   storage quota, as a deployment past it is refused at activation anyway).
//! - `P·(K + 2·BLOCK)`: the link passes over the unpacked tree, `P` = one per target (its
//!   build input) plus one per committed site (its staged content), each at most `K` (the
//!   survey's link pass) plus its destination directory and one new ancestor.
//! - `Σ sidecars`: the rendered config sidecars, in whole blocks.
//! - `FIXED`: the job's own directories (two roots, `src`, `run`, `_functions`, `_servers`,
//!   `_database`) and the two staged DB-file links: [`FIXED`].
//! - `Σ out_t`: each target's artifact (collected, or replayed by a reuse), capped at its output
//!   drive's logical size (`workspace::TargetWrites`).
//!
//! These are worst cases, released as each part proves smaller (`workspace` module docs,
//! "Progressive release"): intake's unused room once intake is done (the job then keeps what it
//! wrote plus `targets_files`), each target's `out_t` down to what it staged, and its link pass
//! once its build input is deleted.
//!
//! **One build VM** (`per_vm`, a slot of the job's `host_writes::VmPool`), the most over the
//! job's targets of:
//!
//! ```text
//! per_vm = scratch + output + source + cache + capture + console log + 2·BLOCK
//! ```
//!
//! drives at logical size (Dockerfile targets at their larger sizes), the cache at the size of
//! the one the target attaches (`dockerfile::cache_bytes`: a Dockerfile target's 16 GiB layer
//! cache, any other target the configured warm-cache size; `warm_cache::attach` drops a longer
//! image) and counted twice for a capture allowance whenever one may attach (the toolchain
//! decides at build time; a layer cache always is), the source image bounded from the survey's
//! content bound, and the console log's ceiling plus a block each for its tail and truncation
//! marker. A target checks its
//! actual need against the slot before writing its source image (`admission::admit`).
//!
//! **VMs at once**: `n = min(targets, max_concurrent)`. The admission asks for `files + per_vm`
//! and up to `n − 1` more `per_vm` steps, and is scaled down to the steps that fit when its
//! turn comes (`fair_admission::Want`); the job then runs at most that many VMs at once.

use super::BuildDeps;
use super::dockerfile;
use super::targets::TargetSpec;
use super::workspace::unpack::Survey;
use super::workspace::{BLOCK, dirent_cost, file_cost};
use crate::fair_admission::Want;
use anyhow::{Context, Result};
use jkbase_common::config::{Builder, ProjectConfig};
use std::path::PathBuf;

/// Headroom (MiB) over its content the RO source image gets.
pub(super) const SOURCE_IMAGE_HEADROOM_MIB: u64 = 16;

/// The job's own directories (two roots, `src`, `run`, `_functions`, `_servers`, `_database`)
/// and the two staged DB-file links.
pub(super) fn fixed() -> u64 {
    7 * BLOCK + dirent_cost("schema.rhype".as_ref()) + dirent_cost("rules.rhype".as_ref())
}

/// A job's worst case (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct JobNeed {
    /// Its own files.
    pub files: u64,
    /// One build VM's slot.
    pub per_vm: u64,
    /// The most VMs it may run at once (0: no targets).
    pub max_vms: u64,
    /// One link pass (`K + 2·BLOCK`): the cap of each target's build input.
    pub pass: u64,
    /// The part of `files` the targets write: `targets·pass + Σ out_t`. After intake, the job
    /// keeps only what it wrote plus this (`JobDisk::settle`).
    pub targets_files: u64,
}

impl JobNeed {
    /// The one admission it asks for: its files and one VM, plus up to `max_vms − 1` more VMs.
    pub(super) fn want(&self) -> Want {
        match self.max_vms {
            0 => Want::exact(self.files),
            n => Want {
                min: self.files + self.per_vm,
                step: self.per_vm,
                extra: n - 1,
            },
        }
    }

    /// How many VMs a grant of `units` (from [`Self::want`]) covers.
    pub(super) fn vms_in(&self, units: u64) -> u64 {
        (units - self.files)
            .checked_div(self.per_vm)
            .unwrap_or(self.max_vms)
            .min(self.max_vms)
    }
}

/// What the job's intake knows before writing: the upload's survey, its manifest and targets,
/// and the rendered sidecars.
pub(super) struct Planned<'a> {
    pub survey: &'a Survey,
    pub config: &'a ProjectConfig,
    pub specs: &'a [TargetSpec],
    pub sidecars: &'a [(PathBuf, Vec<u8>)],
}

/// The job's worst case (module docs). Overflow refuses the build.
pub(super) fn job_need(deps: &BuildDeps, p: &Planned<'_>) -> Result<JobNeed> {
    let too_large = || anyhow::anyhow!("this deploy is too large to account for");

    let committed_sites = p
        .config
        .resolved_sites()
        .iter()
        .filter(|s| !s.built)
        .count();
    let passes = (p.specs.len() + committed_sites) as u64;
    let pass = p.survey.link.checked_add(2 * BLOCK).ok_or_else(too_large)?;
    let sidecars = sum(p.sidecars.iter().map(|(_, b)| file_cost(b.len() as u64)));
    let artifacts = sum(p.specs.iter().map(|s| drives(deps, s).1));
    let targets_files = (p.specs.len() as u64)
        .checked_mul(pass)
        .zip(artifacts)
        .and_then(|(a, b)| a.checked_add(b))
        .ok_or_else(too_large)?;
    let files = [
        Some(p.survey.unpack),
        passes.checked_mul(pass),
        sidecars,
        Some(fixed()),
        artifacts,
    ]
    .into_iter()
    .collect::<Option<Vec<u64>>>()
    .and_then(sum)
    .ok_or_else(too_large)?;

    let source = jkbase_orch::build_image::ro_ext4_size_for_kib(
        p.survey.content.div_ceil(1024),
        SOURCE_IMAGE_HEADROOM_MIB,
    )
    .ok_or_else(too_large)?;
    let mut per_vm = 0;
    for spec in p.specs {
        let (scratch, output) = drives(deps, spec);
        let cache =
            dockerfile::cache_bytes(deps.cache_size_bytes, spec.builder == Builder::Dockerfile);
        let vm = sum([
            scratch,
            output,
            source,
            cache,
            cache,
            deps.console_log_max_bytes,
            2 * BLOCK,
        ])
        .ok_or_else(too_large)?;
        per_vm = per_vm.max(vm);
    }
    let max_vms = p.specs.len().min(deps.max_concurrent.max(1)) as u64;
    let need = JobNeed {
        files,
        per_vm,
        max_vms,
        pass,
        targets_files,
    };
    // Every grant must be representable.
    per_vm
        .checked_mul(max_vms)
        .and_then(|v| v.checked_add(files))
        .context("this deploy is too large to account for")?;
    Ok(need)
}

/// `xs` summed; `None` on overflow.
fn sum(xs: impl IntoIterator<Item = u64>) -> Option<u64> {
    xs.into_iter().try_fold(0u64, u64::checked_add)
}

/// A target's (scratch, output) drive sizes.
fn drives(deps: &BuildDeps, spec: &TargetSpec) -> (u64, u64) {
    dockerfile::drive_sizes(deps, spec.builder == Builder::Dockerfile)
}
