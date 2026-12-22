//! The host-wide build-DISK budget, the disk twin of `build_mem_budget` (design
//! `dockerfile-long-builds-design.md` §6.4, D9). A build VM's RW drives are guest-fillable to
//! their logical size, and the seal-time cache capture writes up to another cache's worth; the
//! storage quota is only checked at intake and counts build caches by allocated blocks, so
//! without this one tenant with several projects could fill the data-dir filesystem and ENOSPC
//! every tenant's data disks.
//!
//! Every build JOB, of every tenant, reserves before it writes anything everything it may make
//! the host write (`build_orchestrator::job_need`: its own files, and the drives and allowances
//! of the build VMs it may run at once), in ONE admission, by the same fair per-tenant policy
//! as memory (`fair_admission`), and releases each part once the files it covers are gone.
//! - **Capacity** = the filesystem's free space (statvfs, re-sampled at every admission) minus
//!   the **reserve**; the room is that minus every outstanding reservation. Subtracting the
//!   reservations double-counts the blocks running builds already wrote (their drives are
//!   preallocated), which errs safe; not subtracting would let builds admitted together
//!   overcommit one sample.
//! - **Reserve** = the unallocated remainder of every tenant data disk (logical minus allocated:
//!   what `storage.rs`'s Reserved view protects, and what those guests may still claim) plus a
//!   fixed floor for host writes no reservation tracks (deploy staging, snapshots, logs, redb).
//! - **Fail closed:** a statvfs or data-disk scan that errs refuses new builds and admits no
//!   waiter until a sample succeeds.
//! - **Scaled to fit:** a job asks for its own files plus one build VM's worth, plus one more
//!   per extra VM it could run at once ([`Want`]); it is granted as many VMs as fit when its
//!   turn comes (at least one) and runs at most that many at once.
//! - **Never fits:** a job whose minimum (its files and ONE VM) wouldn't fit even with every
//!   reservation returned is refused, once a second sample a re-sample interval later agrees
//!   (free space dips for a moment — a capture copy, a snapshot — and one low sample must not
//!   fail a build that fits seconds later). Otherwise it waits (bounded like memory), holding
//!   nothing, re-sampling while it waits, since disk also frees on its own. Disk also FILLS on
//!   its own, so a waiter is refused the same way once its misfit has lasted a re-sample
//!   interval, pinned head included.
//! - **No hold-and-wait, by construction.** A job is admitted once, before its first write, and
//!   never asks this budget again: its build VMs draw on what it was granted (a local pool, no
//!   queue shared with anyone), and its writes are refused, never queued, past it. So every
//!   holder runs to completion and releases without waiting here, and a waiter holds nothing:
//!   no cycle of waits can form, across tenants or within one. (A job's VMs still wait for
//!   MEMORY, but no memory holder waits for anything.) Every held reservation is therefore
//!   returnable, and "can it ever fit" is simply `need > capacity + held`.
//! - Sampling (statvfs + a scan of the data disks) runs on the blocking pool, never on a
//!   runtime thread, and a reservation's release never samples in its `Drop`.
//!
//! Tenant-facing errors are neutral: they name this VM's own need, never the host's free space.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use tracing::{error, warn};

use crate::fair_admission::{Capacity, Denied, FairBudget, Want};

/// A build job's hold on the disk budget (or a part split off it); dropping it returns the bytes
/// and admits whoever is next. RAII, so a cancelled or panicking job releases it too.
pub type DiskReservation = crate::fair_admission::Reservation;

/// How often a waiter re-reads the filesystem for room freed by anything but a build release.
const RESAMPLE_EVERY: Duration = Duration::from_secs(10);

/// One reading of the data-dir filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSample {
    /// Bytes an unprivileged writer may still allocate (`f_bavail`).
    pub free_bytes: u64,
    /// Bytes builds must leave free: unallocated data-disk remainder + floor.
    pub reserve_bytes: u64,
}

impl DiskSample {
    /// Bytes every build VM together may hold right now: free minus the reserve.
    pub fn capacity(&self) -> u64 {
        self.free_bytes.saturating_sub(self.reserve_bytes)
    }
}

/// Where samples come from: the real filesystem, or a test's fake.
pub trait DiskProbe: Send + Sync + 'static {
    fn sample(&self) -> std::io::Result<DiskSample>;
}

/// The data-dir filesystem: build drives (`bj/`), caches (`buildcache/`) and data disks
/// (`data-disks/`) all live on it.
#[derive(Debug)]
pub struct HostDiskProbe {
    pub data_dir: PathBuf,
    pub floor_bytes: u64,
}

impl DiskProbe for HostDiskProbe {
    fn sample(&self) -> std::io::Result<DiskSample> {
        let free_bytes = statvfs_free_bytes(&self.data_dir)?;
        let unallocated = jkbase_common::storage::data_disks_unallocated_bytes(&self.data_dir)?;
        Ok(DiskSample {
            free_bytes,
            reserve_bytes: self.floor_bytes.saturating_add(unallocated),
        })
    }
}

/// `f_bavail * f_frsize` for the filesystem holding `path`. A product that doesn't fit a u64
/// is an error, not a clamp: no real filesystem reports one, so it means a bad reading.
pub(crate) fn statvfs_free_bytes(path: &Path) -> std::io::Result<u64> {
    let st = statvfs(path)?;
    blocks_to_bytes(st.f_bavail, st.f_frsize)
}

pub(crate) fn statvfs(path: &Path) -> std::io::Result<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(st)
}

pub(crate) fn blocks_to_bytes(blocks: u64, block_size: u64) -> std::io::Result<u64> {
    blocks.checked_mul(block_size).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("statvfs reports {blocks} free blocks of {block_size} bytes: overflows"),
        )
    })
}

/// A request that wouldn't fit even with every reservation returned can't be helped by
/// waiting. Returning a held byte gives back at most itself twice (its reservation, and the
/// free space it was written into), so the most room it can ever see is `capacity + held`.
/// Every holder returns what it holds (module docs: no holder waits here). (`held` overstates
/// what returns: a build's persisted cache stays. So this only refuses what certainly never
/// fits; the rest waits, bounded.)
pub fn never_fits(need: u64, capacity: u64, held: u64) -> bool {
    need > capacity.saturating_add(held)
}

/// `bytes` as GiB with one decimal, for messages.
pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// The tenant message when the host can't read its own disk.
const UNREADABLE: &str = "the build host could not check its free disk space; retry the deploy";

/// What a job's reservation covers, for the tenant's messages.
const CONTENTS: &str = "its unpacked source, staged files and one build VM";

/// The tenant message for a job that can never fit, at queueing or at a later sample.
/// Neutral: it names the job's own need, never the host's free space.
fn never_fits_error(bytes: u64) -> anyhow::Error {
    anyhow::anyhow!(
        "this deploy needs {} of build disk ({CONTENTS}), more than this host can make room \
         for; the platform operator must free disk space on the build host",
        gib(bytes),
    )
}

/// Host-wide build-disk budget (bytes). Cheap to share behind an `Arc`.
pub struct BuildDiskBudget {
    budget: FairBudget,
    probe: Arc<dyn DiskProbe>,
    /// How long a misfit must last (and how often waiters re-sample).
    every: Duration,
}

impl std::fmt::Debug for BuildDiskBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildDiskBudget")
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

impl BuildDiskBudget {
    pub fn new(probe: Arc<dyn DiskProbe>, max_wait: Duration) -> Self {
        Self::with_resample(probe, max_wait, RESAMPLE_EVERY)
    }

    /// [`Self::new`] re-sampling every `every`: also how long a misfit must last to be refused.
    pub fn with_resample(probe: Arc<dyn DiskProbe>, max_wait: Duration, every: Duration) -> Self {
        let p = probe.clone();
        let capacity = Box::new(move || match p.sample() {
            Ok(s) => Some(s.capacity()),
            Err(e) => {
                error!(error = %e, "build-disk budget: could not sample the data-dir filesystem; admitting no build");
                None
            }
        });
        Self {
            budget: FairBudget::new(
                max_wait,
                Capacity::Sampled {
                    sample: capacity,
                    every,
                    never_fits,
                },
            ),
            probe,
            every,
        }
    }

    /// A budget no test build can exhaust (an EiB free, no reserve).
    #[cfg(test)]
    pub fn unlimited() -> Self {
        Self::new(
            Arc::new(FixedProbe(Ok(DiskSample {
                free_bytes: 1 << 60,
                reserve_bytes: 0,
            }))),
            Duration::from_secs(3600),
        )
    }

    /// Read the filesystem once, blocking this thread (the boot log).
    pub fn sample(&self) -> std::io::Result<DiskSample> {
        self.probe.sample()
    }

    /// [`FairBudget::reserve_now`]: granted at once if it fits now with nobody queued, or not at
    /// all. Blocks (it samples the filesystem); [`Self::try_reserve`] is the async form.
    pub fn reserve_now(&self, tenant: &str, bytes: u64) -> Option<DiskReservation> {
        self.budget.reserve_now(tenant, bytes)
    }

    /// [`Self::reserve_now`] on the blocking pool: for an optional extra (a build's compile
    /// cache) that is skipped rather than waited for.
    pub async fn try_reserve(self: &Arc<Self>, tenant: &str, bytes: u64) -> Option<DiskReservation> {
        let (budget, tenant) = (self.clone(), tenant.to_string());
        tokio::task::spawn_blocking(move || budget.reserve_now(&tenant, bytes))
            .await
            .ok()
            .flatten()
    }

    /// Build jobs waiting for disk right now.
    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.budget.queued()
    }

    /// Bytes held by every reservation right now.
    #[cfg(test)]
    pub fn held(&self) -> u64 {
        self.budget.held()
    }

    /// Room a seal-time capture may write right now: free space minus the reserve (NOT minus
    /// the reservations: the capturing VM's own allowance is one of them). Blocks: the capture
    /// check calls it on the blocking pool.
    pub fn capture_headroom(&self) -> std::io::Result<u64> {
        self.probe.sample().map(|s| s.capacity())
    }

    /// [`Self::sample`] on the blocking pool.
    async fn sample_off_runtime(&self) -> std::io::Result<DiskSample> {
        let probe = self.probe.clone();
        tokio::task::spawn_blocking(move || probe.sample())
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
    }

    /// Reserve a build job's disk for `tenant` in one admission: `want.min` (its own files and
    /// one build VM) plus as many more VMs' worth as fit, waiting (up to `max_wait`, holding
    /// nothing) for its fair turn. Refused if the host can't be read, or if `want.min` can never
    /// fit on two samples a re-sample interval apart.
    pub async fn reserve(&self, tenant: &str, want: Want) -> Result<DiskReservation> {
        let mut confirming = false;
        loop {
            let sample = match self.sample_off_runtime().await {
                Ok(s) => s,
                Err(e) => {
                    error!(tenant, error = %e, "build-disk budget: could not sample the data-dir filesystem; refusing the build");
                    bail!(UNREADABLE);
                }
            };
            let held = self.budget.held();
            if !never_fits(want.min, sample.capacity(), held) {
                break;
            }
            if confirming {
                warn!(
                    tenant,
                    need = want.min,
                    free = sample.free_bytes,
                    reserve = sample.reserve_bytes,
                    held,
                    "build-disk budget: a build can never fit this host's free disk; refusing it"
                );
                return Err(never_fits_error(want.min));
            }
            confirming = true;
            tokio::time::sleep(self.every).await;
        }
        match self.budget.reserve_scaled(tenant, want).await {
            Ok(r) => Ok(r),
            Err(Denied::NeverFits) => {
                warn!(
                    tenant,
                    need = want.min,
                    "build-disk budget: the host's free disk shrank below what a waiting build \
                     can ever get; refusing it"
                );
                Err(never_fits_error(want.min))
            }
            Err(Denied::WaitedOut(out)) => {
                let secs = out.waited.as_secs();
                if out.own_held > 0 {
                    bail!(
                        "this deploy ({}) waited {secs}s for build disk behind this account's \
                         other running builds ({}); deploy fewer projects at once, or retry",
                        gib(want.min),
                        gib(out.own_held)
                    )
                }
                bail!(
                    "the host's build disk stayed busy for {secs}s (this deploy needs {}); \
                     retry the deploy",
                    gib(want.min)
                )
            }
        }
    }
}

/// A probe that always answers the same.
#[cfg(test)]
pub struct FixedProbe(pub std::result::Result<DiskSample, std::io::ErrorKind>);

#[cfg(test)]
impl DiskProbe for FixedProbe {
    fn sample(&self) -> std::io::Result<DiskSample> {
        self.0.map_err(std::io::Error::from)
    }
}

#[cfg(test)]
#[path = "build_disk_budget_tests.rs"]
mod tests;
