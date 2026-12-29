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
//! - **Fixed at intake.** The ledger holds the part of the job's one admission that covers its
//!   own files (`job_need`: the unpacked upload, its link passes, sidecars and every target's
//!   collection), granted before the first write. It never grows: a charge past it is
//!   REFUSED, never queued, so a job's writes never wait on the budget (`build_disk_budget`'s
//!   module docs: no hold-and-wait). The bound is worst-case, so only a write past what the
//!   upload and the target sizes allow (a hostile one) is ever refused.
//! - **Build VMs** draw their drives from the job's VM slots (`host_writes::VmPool`), not from
//!   here. A slot whose files couldn't be deleted passes its bytes to this ledger ([`absorb`]),
//!   held until the trees are gone.
//! - **Costs.** A file costs its data in whole blocks ([`file_cost`]); a directory, symlink or
//!   other entry one [`BLOCK`]; a hard link to a file the job already holds one directory entry
//!   ([`dirent_cost`]); a hard link to a file the job does NOT hold (a build-cache entry, which
//!   may be pruned while the link lives) the file's whole cost. A charge is returned before
//!   teardown only when its files are known deleted (a target's build input, deleted with its
//!   scratch: [`TargetWrites::deleted`]); otherwise the ledger only over-holds.
//! - **Progressive release.** The admission is worst-case; what a finished part of the job did
//!   not use goes back to the budget at once, never later than it is known: after intake,
//!   everything beyond what was written and what the targets may still write ([`settle`]);
//!   when a target's [`TargetWrites`] is done, the rest of its cap beyond what it wrote (in
//!   whole blocks); when its build input is deleted, all of it. A release only gives bytes
//!   back, never waits, and never goes below what is charged: **held ≥ charged ≥ the bytes
//!   that exist**, and every write is charged before it is made and refused past held.
//! - **Teardown.** Dropping the last handle deletes the workspace (and the staged tree, unless it
//!   was handed back) and only then releases the reservations. If a delete fails, the bytes stay
//!   and so do their reservations: they are leaked for the life of the process, never released.
//! - **Canonical roots.** The trees are known by their canonical paths (resolved once, at
//!   open), so a write under a canonicalized path (`stage_db_file`, `resolve_in_source`) is
//!   recognised as the job's however the data dir is spelled (a symlink, a relative path).
//!
//! [`absorb`]: JobDisk::absorb
//! [`settle`]: JobDisk::settle

pub(crate) mod ops;
pub(crate) mod unpack;

use crate::build_disk_budget::{DiskReservation, gib};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// The allocation unit: a file costs whole blocks, an empty one (a directory, a symlink) one.
pub(crate) const BLOCK: u64 = 4096;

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
/// (`&JobDisk`) or one target's [`TargetWrites`].
pub(crate) trait Charge {
    /// The job whose trees the writes land in.
    fn job(&self) -> &JobDisk;
    /// Charge `bytes` for `what` BEFORE writing them; refused (nothing charged) past the
    /// charger's limit. Never waits.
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
    ledger: Mutex<Ledger>,
    /// Set when the staged tree is handed back: teardown then leaves it.
    keep_staged: AtomicBool,
    link: LinkFn,
}

struct Ledger {
    reservations: Vec<DiskReservation>,
    /// Sum of `reservations`.
    held: u64,
    /// Bytes written (or about to be) under them. Never above `held`.
    charged: u64,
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
    /// Open a job over `workspace` and `staged`, its files covered by `files` (the part of its
    /// admission for them): resolve the trees to canonical paths, clear what a crashed run left
    /// there, then create both, charged.
    pub(crate) async fn open(
        files: DiskReservation,
        workspace: PathBuf,
        staged: PathBuf,
    ) -> Result<Arc<Self>> {
        tokio::task::spawn_blocking(move || {
            let job = Arc::new(Self::new(
                files,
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
        files: DiskReservation,
        workspace: PathBuf,
        staged: PathBuf,
        link: Option<LinkFn>,
    ) -> Self {
        Self {
            workspace,
            staged,
            ledger: Mutex::new(Ledger {
                held: files.units(),
                charged: 0,
                reservations: vec![files],
            }),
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

    /// A job over `root/ws` and `root/staged` for tests, holding `held` bytes of `budget`
    /// (taken without a runtime). `link` stands in for `hard_link`.
    #[cfg(test)]
    pub(crate) fn for_test_with(
        root: &Path,
        budget: &crate::build_disk_budget::BuildDiskBudget,
        held: u64,
        link: Option<LinkFn>,
    ) -> Arc<Self> {
        let files = budget
            .reserve_now("tenant:test", held)
            .expect("a test job's hold fits");
        let job = Self::new(
            files,
            canonical_root(&root.join("ws")).unwrap(),
            canonical_root(&root.join("staged")).unwrap(),
            link,
        );
        job.create_roots().unwrap();
        Arc::new(job)
    }

    /// A test job holding more than any test writes.
    #[cfg(test)]
    pub(crate) fn for_test(root: &Path) -> Arc<Self> {
        Self::for_test_with(
            root,
            &crate::build_disk_budget::BuildDiskBudget::unlimited(),
            1 << 40,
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

    /// Take `bytes` from what is held, or refuse (nothing taken) past it.
    fn take(&self, bytes: u64, what: &str) -> Result<()> {
        let mut l = self.lock();
        let want = l
            .charged
            .checked_add(bytes)
            .filter(|&w| w <= l.held)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{what} would take this deploy's unpacked source and staged files past the \
                     {} reserved for them when it started",
                    gib(l.held)
                )
            })?;
        l.charged = want;
        Ok(())
    }

    /// Take over `r`, every byte of it charged: a build VM slot whose files couldn't be deleted
    /// covers bytes that outlive the target, so the job holds it until teardown.
    pub(crate) fn absorb(&self, r: DiskReservation) {
        let units = r.units();
        if units == 0 {
            return;
        }
        let mut l = self.lock();
        l.held += units;
        l.charged += units;
        l.reservations.push(r);
    }

    fn uncharge(&self, bytes: u64) {
        let mut l = self.lock();
        l.charged = l.charged.saturating_sub(bytes);
    }

    /// Intake is done: keep what is charged plus `outstanding` (all the job's targets may still
    /// write, `job_need`) and release the rest — the unused part of the link passes, sidecars
    /// and directories bounds.
    pub(crate) fn settle(&self, outstanding: u64) {
        self.release_with(|l| l.held - l.charged.saturating_add(outstanding).min(l.held));
    }

    /// Uncharge `uncharge` (bytes known deleted) and release `release` bytes of room a finished
    /// part of the job can no longer use, in one step. Never releases below what stays charged.
    fn release(&self, uncharge: u64, release: u64) {
        self.release_with(|l| {
            l.charged = l.charged.saturating_sub(uncharge);
            release
        });
    }

    /// Release what `f` returns (after it updates the ledger), capped at what is held and not
    /// charged. The split-off reservations are dropped outside the ledger lock: each drop
    /// admits the budget's next waiter.
    fn release_with(&self, f: impl FnOnce(&mut Ledger) -> u64) {
        let freed = {
            let mut l = self.lock();
            let n = f(&mut l).min(l.held - l.charged);
            l.held -= n;
            split_from(&mut l.reservations, n)
        };
        drop(freed);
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
        self.take(bytes, what)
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
        let ledger = self.ledger.get_mut().unwrap_or_else(|p| p.into_inner());
        let reservations = std::mem::take(&mut ledger.reservations);
        if stuck {
            tracing::error!(
                workspace = %self.workspace.display(),
                staged = %self.staged.display(),
                held = ledger.held,
                "a build's files could not all be deleted; keeping their build-disk reservation \
                 until restart"
            );
            std::mem::forget(reservations);
        }
    }
}

/// Split `n` units (at most all of them) off `rs`, newest first, dropping emptied entries.
fn split_from(rs: &mut Vec<DiskReservation>, mut n: u64) -> Vec<DiskReservation> {
    let mut out = Vec::new();
    for r in rs.iter_mut().rev() {
        if n == 0 {
            break;
        }
        let part = r.split_off(n);
        n -= part.units();
        out.push(part);
    }
    rs.retain(|r| r.units() > 0);
    out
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

/// One part of a target's host writes, bounded by `cap` and charged to the job's ledger, whose
/// admission set that cap aside (`job_need`): its collected artifact, or the one a build-cache
/// reuse replays (`cap` = its output drive's size, all an artifact can be; a reuse that fails
/// partway and the collection after it share the one cap), or its build input's link pass
/// (`cap` = one link pass over the upload).
///
/// Dropping it ends its writes: the rest of its cap beyond what it charged, rounded up to whole
/// blocks, is released (what it charged stays held while its files exist). [`Self::deleted`]
/// also returns what it charged, once its files are known gone.
pub(crate) struct TargetWrites {
    job: Arc<JobDisk>,
    cap: u64,
    charged: u64,
}

impl TargetWrites {
    /// A target's writes, capped at `cap`.
    pub(crate) fn new(job: Arc<JobDisk>, cap: u64) -> Self {
        Self {
            job,
            cap,
            charged: 0,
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

    /// Its files are deleted (the caller saw every one go): give back its charges and its
    /// whole cap.
    pub(crate) fn deleted(mut self) {
        let charged = std::mem::take(&mut self.charged);
        self.job.release(charged, self.cap);
        self.cap = 0;
    }
}

impl Drop for TargetWrites {
    /// No more writes: release the cap beyond what was charged, in whole blocks.
    fn drop(&mut self) {
        let kept = self.charged.next_multiple_of(BLOCK).min(self.cap);
        self.job.release(0, self.cap - kept);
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
        (&*self.job).charge(bytes, what)?;
        self.charged += bytes;
        Ok(())
    }

    fn refund(&mut self, bytes: u64) {
        let bytes = bytes.min(self.charged);
        self.job.uncharge(bytes);
        self.charged -= bytes;
    }
}

#[cfg(test)]
mod tests;
