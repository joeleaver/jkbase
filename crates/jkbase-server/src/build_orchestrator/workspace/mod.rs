//! A build job's host files and the build disk that covers them (design
//! `dockerfile-long-builds-design.md` §6.4, "Host disk admission").
//!
//! **Invariant: no host byte a tenant sizes is written before a build-disk reservation covers
//! it, and that reservation is held for as long as the byte exists.** A [`JobDisk`] owns the
//! job's two trees: its throwaway workspace (`builds/<project>/<id>/`: the unpacked upload, each
//! target's build input, images and collection temporaries) and its staged deployment
//! (`hosting/<project>/.staging-build-<id>/`). Every write into either goes through a
//! [`Charge`] — the job itself, or one target's [`TargetWrites`] — that charges the write's host
//! cost BEFORE making it. The write ops in [`ops`] and [`unpack`] are the only writers of tenant-
//! sized bytes; each refuses a path outside the job's trees. Every charge lands in the job's
//! ledger, whose reservations are released only once both trees are gone (or the staged one is
//! handed back to the deploy path, where the storage quota takes over what is kept).
//!
//! - **Growth by admission.** The job reserves nothing up front: a charge past what it holds
//!   asks the host-wide [`BuildDiskBudget`] for more (at least [`GROW_STEP`]), through the same
//!   fair per-tenant admission as build VMs, so it waits its turn and is refused like one. What
//!   it may grow to is the project's storage quota (`storage_bytes_max`): a deployment over it
//!   is refused at activation anyway, so an upload that unpacks past it can only be a bomb.
//! - **Build VMs** keep their own reservations (`admission`), held by the target's
//!   `TargetScratch` until its images are deleted. Collection is funded by the VM's collection
//!   allowance, split off into the target's [`TargetWrites`]; what collection writes passes into
//!   the job's ledger and stays held until the job's trees are gone — a failed collection's too.
//! - **Costs.** A file costs its data in whole blocks ([`file_cost`]); a directory, symlink or
//!   other entry one [`BLOCK`]; a hard link to a file the job already holds one directory entry
//!   ([`dirent_cost`]); a hard link to a file the job does NOT hold (a build-cache entry, which
//!   may be pruned while the link lives) the file's whole cost. Charges are never returned when
//!   a file is deleted before teardown: the ledger only over-holds.
//! - **Teardown.** Dropping the last handle deletes the workspace (and the staged tree, unless it
//!   was handed back) and only then releases the reservations. If a delete fails, the bytes stay
//!   and so do their reservations: they are leaked for the life of the process, never released.
//!
//! - **One group.** Everything the job holds is one [`Group`] in the budget: released only when
//!   the job ends, so the job's own requests (its build VMs, its growth) never count on it
//!   coming back, and its growth is served ahead of every waiting VM (`fair_admission`).
//! - **Canonical roots.** The trees are known by their canonical paths (resolved once, at
//!   open), so a write under a canonicalized path (`stage_db_file`, `resolve_in_source`) is
//!   recognised as the job's however the data dir is spelled (a symlink, a relative path).
//!
//! Growth blocks on the async budget, so a charge runs on the blocking pool (every writer here
//! is filesystem-bound and runs there anyway); a charge that fits what is held never waits.

pub(crate) mod ops;
pub(crate) mod unpack;

use crate::build_disk_budget::{BuildDiskBudget, DiskHolder, DiskReservation, gib};
use crate::fair_admission::Group;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// The allocation unit: a file costs whole blocks, an empty one (a directory, a symlink) one.
pub(crate) const BLOCK: u64 = 4096;

/// The least a job grows its reservation by, so a tree of many small files doesn't take one
/// admission per file.
pub(crate) const GROW_STEP: u64 = 64 << 20;

/// What a file of `len` bytes may allocate on the host: whole blocks, at least one.
pub(crate) fn file_cost(len: u64) -> u64 {
    len.div_ceil(BLOCK).max(1).saturating_mul(BLOCK)
}

/// What one more name in a directory may allocate: an ext4 directory entry (8 bytes of header
/// plus the name, 4-aligned).
pub(crate) fn dirent_cost(name: &std::ffi::OsStr) -> u64 {
    (8 + name.len() as u64).next_multiple_of(4)
}

/// Something host writes are charged to before they are made: the job's own ledger
/// (`&JobDisk`, which grows by admission) or one target's [`TargetWrites`].
pub(crate) trait Charge {
    /// The job whose trees the writes land in.
    fn job(&self) -> &JobDisk;
    /// Charge `bytes` for `what` BEFORE writing them; refused (nothing charged) past the
    /// charger's limit, or if the host can't make room. Runs on the blocking pool.
    fn charge(&mut self, bytes: u64, what: &str) -> Result<()>;
    /// Give back `bytes` charged for a write that turned out smaller, or never happened.
    fn refund(&mut self, bytes: u64);
}

/// How a job hard-links: a seam for tests, since a link that fails must fail the write, never
/// fall back to an uncharged copy.
pub(crate) type LinkFn = fn(&Path, &Path) -> std::io::Result<()>;

/// One build job's trees and the reservations covering them (module docs). Shared by the job's
/// target tasks behind an `Arc`; dropping the last handle tears it down.
pub(crate) struct JobDisk {
    /// Canonical (module docs).
    workspace: PathBuf,
    /// Canonical (module docs).
    staged: PathBuf,
    tenant: String,
    /// The budget group of everything the job holds (module docs).
    group: Group,
    budget: Arc<BuildDiskBudget>,
    /// The most the job may grow to by admission (bytes absorbed from build VMs don't count).
    limit: u64,
    ledger: Mutex<Ledger>,
    /// Set when the staged tree is handed back: teardown then leaves it.
    keep_staged: AtomicBool,
    link: LinkFn,
}

#[derive(Default)]
struct Ledger {
    reservations: Vec<DiskReservation>,
    /// Sum of `reservations`.
    held: u64,
    /// Bytes written (or about to be) under them. Never above `held`.
    charged: u64,
    /// Bytes the job reserved by growing (granted or being asked for), against `limit`.
    grown: u64,
}

impl std::fmt::Debug for JobDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobDisk")
            .field("workspace", &self.workspace)
            .field("staged", &self.staged)
            .finish_non_exhaustive()
    }
}

impl JobDisk {
    /// Open a job over `workspace` and `staged`: resolve them to canonical paths, clear what
    /// a crashed run left there, then create both trees, charged. `tenant` is the fairness key
    /// (`admission::tenant_key`), `limit` what the job may grow to.
    pub(crate) async fn open(
        budget: Arc<BuildDiskBudget>,
        tenant: String,
        limit: u64,
        workspace: PathBuf,
        staged: PathBuf,
    ) -> Result<Arc<Self>> {
        tokio::task::spawn_blocking(move || {
            let job = Arc::new(Self::new(
                budget,
                tenant,
                limit,
                canonical_root(&workspace)?,
                canonical_root(&staged)?,
                None,
            ));
            job.create_roots()?;
            Ok(job)
        })
        .await
        .context("build workspace task")?
    }

    fn new(
        budget: Arc<BuildDiskBudget>,
        tenant: String,
        limit: u64,
        workspace: PathBuf,
        staged: PathBuf,
        link: Option<LinkFn>,
    ) -> Self {
        Self {
            workspace,
            staged,
            tenant,
            group: Group::fresh(),
            budget,
            limit,
            ledger: Mutex::new(Ledger::default()),
            keep_staged: AtomicBool::new(false),
            link: link.unwrap_or(|a, b| std::fs::hard_link(a, b)),
        }
    }

    fn create_roots(&self) -> Result<()> {
        for root in [&self.workspace, &self.staged] {
            // A crashed run's leftovers: nothing covers them, so they go first. (The parents
            // are host-made, `builds/<project>` and `hosting/<project>`: `canonical_root`.)
            let _ = std::fs::remove_dir_all(root);
            (&*self).charge(BLOCK, "the build's workspace")?;
            std::fs::create_dir(root).with_context(|| format!("create {}", root.display()))?;
        }
        Ok(())
    }

    /// A job over `root/ws` and `root/staged` for tests, holding `held` bytes up front (taken
    /// without a runtime) and growing by admission on `budget` up to `limit`. `link` stands in
    /// for `hard_link`.
    #[cfg(test)]
    pub(crate) fn for_test_with(
        root: &Path,
        budget: Arc<BuildDiskBudget>,
        held: u64,
        limit: u64,
        link: Option<LinkFn>,
    ) -> Arc<Self> {
        let job = Self::new(
            budget,
            "tenant:test".into(),
            limit,
            canonical_root(&root.join("ws")).unwrap(),
            canonical_root(&root.join("staged")).unwrap(),
            link,
        );
        let mut r = job
            .budget
            .reserve_now(&job.tenant, held)
            .expect("a test job's starting hold fits");
        r.join(job.group);
        {
            let mut l = job.lock();
            l.held = held;
            l.reservations.push(r);
        }
        job.create_roots().unwrap();
        Arc::new(job)
    }

    /// A test job that never needs to grow.
    #[cfg(test)]
    pub(crate) fn for_test(root: &Path) -> Arc<Self> {
        Self::for_test_with(
            root,
            Arc::new(BuildDiskBudget::unlimited()),
            1 << 40,
            u64::MAX,
            None,
        )
    }

    /// The job's throwaway tree.
    pub(crate) fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The deployment being staged.
    pub(crate) fn staged(&self) -> &Path {
        &self.staged
    }

    /// Bytes charged to the job's ledger so far.
    #[cfg(test)]
    pub(crate) fn charged(&self) -> u64 {
        self.lock().charged
    }

    /// Bytes the job's ledger holds reserved.
    #[cfg(test)]
    pub(crate) fn held(&self) -> u64 {
        self.lock().held
    }

    /// The budget group of everything the job holds: its build VMs ask beside it.
    pub(crate) fn group(&self) -> Group {
        self.group
    }

    /// Refuse a write to `path` unless it lands strictly inside one of the job's trees. The
    /// roots are canonical, so `path` must be spelled from them (or canonicalized).
    pub(crate) fn owns(&self, path: &Path) -> Result<()> {
        let inside = |root: &Path| path.starts_with(root) && path != root;
        let climbs = path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        if climbs || !(inside(&self.workspace) || inside(&self.staged)) {
            bail!(
                "refusing a build host write outside the job's trees: {}",
                path.display()
            );
        }
        Ok(())
    }

    /// Hard-link `from` to `to` (see [`LinkFn`]).
    pub(crate) fn hard_link(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        (self.link)(from, to)
    }

    fn lock(&self) -> MutexGuard<'_, Ledger> {
        // Every critical section is a few panic-free integer updates.
        self.ledger.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Take `bytes` from what is held, or book (against `limit`) how much to grow by.
    fn take_or_ask(&self, bytes: u64) -> Result<Option<u64>> {
        let mut l = self.lock();
        let want = l
            .charged
            .checked_add(bytes)
            .context("a build host write too large to account for")?;
        if want <= l.held {
            l.charged = want;
            return Ok(None);
        }
        let short = want - l.held;
        let room = self.limit.saturating_sub(l.grown);
        if short > room {
            bail!(
                "this deploy's unpacked source and staged files would pass {} (the project's \
                 storage quota)",
                gib(self.limit)
            );
        }
        let ask = short.max(GROW_STEP).min(room);
        l.grown += ask;
        Ok(Some(ask))
    }

    /// Book a growth the budget granted, or (`None`) undo one it refused.
    fn grown(&self, ask: u64, granted: Option<DiskReservation>) {
        let mut l = self.lock();
        match granted {
            Some(r) => {
                l.held += ask;
                l.reservations.push(r);
            }
            None => l.grown -= ask,
        }
    }

    /// Take over `r`, every byte of it charged: what a target wrote under its own reservation
    /// now outlives the target, so the job holds it until teardown.
    pub(crate) fn absorb(&self, mut r: DiskReservation) {
        let units = r.units();
        if units == 0 {
            return;
        }
        r.join(self.group);
        let mut l = self.lock();
        l.held += units;
        l.charged += units;
        l.reservations.push(r);
    }

    fn uncharge(&self, bytes: u64) {
        let mut l = self.lock();
        l.charged = l.charged.saturating_sub(bytes);
    }

    /// Hand the staged tree back (`keep_staged`) or not, then tear the job down on the blocking
    /// pool (module docs). A handle still alive elsewhere (a blocking write a cancelled task
    /// left running) defers the teardown to the last of them.
    pub(crate) async fn close(self: Arc<Self>, keep_staged: bool) {
        self.keep_staged.store(keep_staged, Ordering::SeqCst);
        let _ = tokio::task::spawn_blocking(move || drop(self)).await;
    }
}

impl Charge for &JobDisk {
    fn job(&self) -> &JobDisk {
        self
    }

    fn charge(&mut self, bytes: u64, what: &str) -> Result<()> {
        loop {
            let Some(ask) = self
                .take_or_ask(bytes)
                .with_context(|| format!("charge {what}"))?
            else {
                return Ok(());
            };
            let granted = tokio::runtime::Handle::try_current()
                .context("a build host write that needs more build disk ran outside the runtime")
                .and_then(|rt| {
                    rt.block_on(self.budget.reserve(
                        &self.tenant,
                        DiskHolder::JobFiles(self.group),
                        ask,
                    ))
                });
            match granted {
                Ok(r) => self.grown(ask, Some(r)),
                Err(e) => {
                    self.grown(ask, None);
                    return Err(e).with_context(|| format!("reserve build disk for {what}"));
                }
            }
        }
    }

    fn refund(&mut self, bytes: u64) {
        self.uncharge(bytes);
    }
}

impl Drop for JobDisk {
    /// Teardown (module docs): delete, then release — or, if anything couldn't be deleted, keep
    /// holding (leak) the reservations, since the bytes they cover are still there.
    fn drop(&mut self) {
        let mut stuck = remove_tree(&self.workspace);
        if !self.keep_staged.load(Ordering::SeqCst) {
            stuck |= remove_tree(&self.staged);
        }
        let ledger = std::mem::take(self.ledger.get_mut().unwrap_or_else(|p| p.into_inner()));
        if stuck {
            tracing::error!(
                workspace = %self.workspace.display(),
                staged = %self.staged.display(),
                held = ledger.held,
                "a build's files could not all be deleted; keeping their build-disk reservation \
                 until restart"
            );
            std::mem::forget(ledger.reservations);
        }
    }
}

/// `root` with its parent created (host-made: `builds/<project>`, `hosting/<project>`) and
/// resolved to its canonical path, so the job's trees have one spelling (module docs).
fn canonical_root(root: &Path) -> Result<PathBuf> {
    let (Some(parent), Some(name)) = (root.parent(), root.file_name()) else {
        bail!("a build tree needs a parent and a name: {}", root.display());
    };
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let parent = parent
        .canonicalize()
        .with_context(|| format!("resolve {}", parent.display()))?;
    Ok(parent.join(name))
}

/// Delete `root`; true if something is left.
fn remove_tree(root: &Path) -> bool {
    match std::fs::remove_dir_all(root) {
        Ok(()) => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            tracing::warn!(path = %root.display(), error = %e, "could not delete a build tree");
            std::fs::symlink_metadata(root).is_ok()
        }
    }
}

/// One target's host writes: bounded by `cap` (its output drive's size: all an artifact can
/// be), drawn first from its funding — the collection allowance split off its build VM's
/// reservation — and past that (a build-cache reuse has none) grown on the job's ledger. On
/// drop, what it drew from its funding passes to the job (held until teardown) and the rest of
/// the funding is released.
pub(crate) struct TargetWrites {
    job: Arc<JobDisk>,
    cap: u64,
    charged: u64,
    funding: Option<DiskReservation>,
    funding_used: u64,
    /// The part of `charged` that went to the job's ledger directly.
    on_job: u64,
}

impl TargetWrites {
    /// Writes funded by `allowance` (the build VM's collection allowance), capped at its size.
    pub(crate) fn funded(job: Arc<JobDisk>, allowance: DiskReservation) -> Self {
        Self {
            job,
            cap: allowance.units(),
            charged: 0,
            funding: Some(allowance),
            funding_used: 0,
            on_job: 0,
        }
    }

    /// Writes with no funding of their own (a build-cache reuse), capped at `cap`.
    pub(crate) fn growing(job: Arc<JobDisk>, cap: u64) -> Self {
        Self {
            job,
            cap,
            charged: 0,
            funding: None,
            funding_used: 0,
            on_job: 0,
        }
    }

    /// Bytes still writable under the cap.
    pub(crate) fn left(&self) -> u64 {
        self.cap - self.charged
    }

    /// Bytes charged so far.
    #[cfg(test)]
    pub(crate) fn charged(&self) -> u64 {
        self.charged
    }
}

impl Charge for TargetWrites {
    fn job(&self) -> &JobDisk {
        &self.job
    }

    fn charge(&mut self, bytes: u64, what: &str) -> Result<()> {
        if bytes > self.left() {
            bail!(
                "{what} would take this build's collected output past its {} limit (the size \
                 of its output drive)",
                gib(self.cap)
            );
        }
        let funded_left = self
            .funding
            .as_ref()
            .map_or(0, |f| f.units() - self.funding_used);
        if bytes <= funded_left {
            self.funding_used += bytes;
        } else {
            (&*self.job).charge(bytes, what)?;
            self.on_job += bytes;
        }
        self.charged += bytes;
        Ok(())
    }

    fn refund(&mut self, bytes: u64) {
        let bytes = bytes.min(self.charged);
        let from_job = bytes.min(self.on_job);
        self.job.uncharge(from_job);
        self.on_job -= from_job;
        self.funding_used -= bytes - from_job;
        self.charged -= bytes;
    }
}

impl Drop for TargetWrites {
    fn drop(&mut self) {
        if let Some(mut funding) = self.funding.take() {
            self.job.absorb(funding.split_off(self.funding_used));
        }
    }
}

#[cfg(test)]
mod tests;
