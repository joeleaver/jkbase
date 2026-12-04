//! The host-wide build-DISK budget, the disk twin of `build_mem_budget` (design
//! `dockerfile-long-builds-design.md` §6.4, D9). A build VM's RW drives are guest-fillable to
//! their logical size, and the seal-time cache capture writes up to another cache's worth; the
//! storage quota is only checked at intake and counts build caches by allocated blocks, so
//! without this one tenant with several projects could fill the data-dir filesystem and ENOSPC
//! every tenant's data disks.
//!
//! Every build VM, of every tenant, reserves before it boots everything it may make the host
//! write (`build_orchestrator::admission::disk_need`: its drives at logical size, its source
//! image, a capture allowance and a collection allowance), admitted by the same fair
//! per-tenant policy as memory (`fair_admission`), and releases it once those files are gone.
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
//! - A VM bigger than the capacity even with every returnable reservation returned is refused,
//!   once a
//!   second sample a re-sample interval later agrees (free space dips for a moment — a capture
//!   copy, a snapshot — and one low sample must not fail a build that fits seconds later);
//!   otherwise it waits (bounded like memory), re-sampling while it waits, since disk also
//!   frees on its own (a deleted project, a pruned deployment). Disk also FILLS on its own,
//!   so a waiter is refused the same way once its misfit has lasted a re-sample interval,
//!   pinned head included: a head pinned for room that will never come would otherwise hold
//!   every other build until `max_wait` and fail it.
//! - Two kinds of holder reserve here ([`DiskHolder`]): a build VM (everything it may make the
//!   host write), and a build job's own files (`build_orchestrator::workspace::JobDisk`: the
//!   unpacked upload and every host file the job stages), which grow by admission as written.
//!   A job's files are a [`Group`]: they are released only when the job ends, so for the job's
//!   own requests (its VMs, its growth) they count as staying, never as room that may come
//!   back. Otherwise a job holding 20 GiB whose VM needs 60 GiB of a 70 GiB capacity would wait,
//!   pinned as the head, for room its own job holds until `max_wait`, stalling every tenant. And
//!   the job's growth goes before every other waiter (`fair_admission`'s module docs), so it
//!   never queues behind its own (or anyone's) pinned VM.
//! - Sampling (statvfs + a scan of the data disks) runs on the blocking pool, never on a
//!   runtime thread, and a reservation's release never samples in its `Drop`.
//!
//! Tenant-facing errors are neutral: they name this VM's own need, never the host's free space.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use tracing::{error, warn};

use crate::fair_admission::{Ask, Capacity, Denied, FairBudget, Group};

/// One build VM's hold on the disk budget; dropping it returns the bytes and admits whoever is
/// next. RAII, so a cancelled or panicking target releases it too.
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
fn statvfs_free_bytes(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    blocks_to_bytes(st.f_bavail, st.f_frsize)
}

fn blocks_to_bytes(blocks: u64, block_size: u64) -> std::io::Result<u64> {
    blocks.checked_mul(block_size).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("statvfs reports {blocks} free blocks of {block_size} bytes: overflows"),
        )
    })
}

/// A request that wouldn't fit even with every `returnable` reservation returned can't be
/// helped by waiting. Returning a held byte gives back at most itself twice (its reservation,
/// and the free space it was written into), so the most room it can ever see is
/// `capacity + returnable` minus what stays held: the `stuck` holdings of its own job, which
/// are released only after it is answered. (`returnable` overstates what returns: running
/// builds' persisted caches stay. So this only refuses what certainly never fits; the rest
/// waits, bounded.)
pub fn never_fits(need: u64, capacity: u64, returnable: u64, stuck: u64) -> bool {
    need > capacity.saturating_add(returnable).saturating_sub(stuck)
}

/// `bytes` as GiB with one decimal, for messages.
pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// The tenant message when the host can't read its own disk.
const UNREADABLE: &str = "the build host could not check its free disk space; retry the deploy";

/// Who a reservation is for: it words the tenant's messages, and says which job's holdings
/// can't come back while it waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskHolder {
    /// One build VM (its drives, source image, capture and collection allowances), of a job's
    /// files group when it has one.
    BuildVm(Option<Group>),
    /// A build job's own host files: its unpacked upload and what it stages from it.
    JobFiles(Group),
}

impl DiskHolder {
    fn subject(self) -> &'static str {
        match self {
            Self::BuildVm(_) => "this build VM",
            Self::JobFiles(_) => "this deploy's unpacked source and staged files",
        }
    }

    fn contents(self) -> &'static str {
        match self {
            Self::BuildVm(_) => " (its drives, source image and collected artifacts)",
            Self::JobFiles(_) => "",
        }
    }

    fn ask(self) -> Ask {
        match self {
            Self::BuildVm(None) => Ask::Plain,
            Self::BuildVm(Some(job)) => Ask::Beside(job),
            Self::JobFiles(job) => Ask::Grow(job),
        }
    }
}

/// The tenant message for a holder that can never fit, at queueing or at a later sample.
/// Neutral: it names this holder's own need, never the host's free space.
fn never_fits_error(holder: DiskHolder, bytes: u64) -> anyhow::Error {
    anyhow::anyhow!(
        "{} needs {} of build disk{}, more than this host can make room for; the platform \
         operator must free disk space on the build host",
        holder.subject(),
        gib(bytes),
        holder.contents(),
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

    /// [`FairBudget::reserve_now`]: a test's holding, granted at once or not at all.
    #[cfg(test)]
    pub fn reserve_now(&self, tenant: &str, bytes: u64) -> Option<DiskReservation> {
        self.budget.reserve_now(tenant, bytes)
    }

    /// Build VMs waiting for disk right now.
    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.budget.queued()
    }

    /// Bytes held by every reservation right now.
    #[cfg(test)]
    pub fn held(&self) -> u64 {
        self.budget.held_total()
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

    /// Reserve `bytes` of build disk for one `holder` of `tenant`, waiting (up to `max_wait`)
    /// for its fair turn (a job's growth first). Refused if the host can't be read, or if it can never fit on two
    /// samples a re-sample interval apart.
    pub async fn reserve(
        &self,
        tenant: &str,
        holder: DiskHolder,
        bytes: u64,
    ) -> Result<DiskReservation> {
        let mut confirming = false;
        loop {
            let sample = match self.sample_off_runtime().await {
                Ok(s) => s,
                Err(e) => {
                    error!(tenant, error = %e, "build-disk budget: could not sample the data-dir filesystem; refusing the build");
                    bail!(UNREADABLE);
                }
            };
            let (returnable, stuck) = self.budget.held_split(holder.ask());
            if !never_fits(bytes, sample.capacity(), returnable, stuck) {
                break;
            }
            if confirming {
                warn!(
                    tenant,
                    need = bytes,
                    free = sample.free_bytes,
                    reserve = sample.reserve_bytes,
                    returnable,
                    stuck,
                    ?holder,
                    "build-disk budget: a build can never fit this host's free disk; refusing it"
                );
                return Err(never_fits_error(holder, bytes));
            }
            confirming = true;
            tokio::time::sleep(self.every).await;
        }
        match self.budget.reserve_as(tenant, bytes, holder.ask()).await {
            Ok(r) => Ok(r),
            Err(Denied::NeverFits) => {
                warn!(
                    tenant,
                    need = bytes,
                    ?holder,
                    "build-disk budget: the host's free disk shrank below what a waiting build \
                     can ever get; refusing it"
                );
                Err(never_fits_error(holder, bytes))
            }
            Err(Denied::WaitedOut(out)) => {
                let secs = out.waited.as_secs();
                let subject = holder.subject();
                if out.own_held > 0 {
                    bail!(
                        "{subject} ({}) waited {secs}s for build disk behind this account's \
                         other running builds ({}); deploy fewer projects at once, or retry",
                        gib(bytes),
                        gib(out.own_held)
                    )
                }
                bail!(
                    "the host's build disk stayed busy for {secs}s ({subject} needs {}); \
                     retry the deploy",
                    gib(bytes)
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
