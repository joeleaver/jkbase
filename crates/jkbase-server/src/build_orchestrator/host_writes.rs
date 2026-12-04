//! A job's build-VM slots, and a target's throwaway host files.
//!
//! **Slots.** A job's one disk admission (`job_need`) covers `n` build VMs at once, each up to
//! `per_vm` bytes (its drives, source image, capture allowance and console log). [`VmPool`]
//! holds that part of the reservation and hands it out as `n` uniform slots: a target takes one
//! for its whole run (it also bounds how many targets of the job run at once), so its VM never
//! asks the host-wide budget for anything and never queues behind another tenant: a slot wait
//! is local to the job, behind the job's own targets, each of which finishes without waiting on
//! the disk budget. The pool's bytes are released when the last slot is returned and the pool
//! dropped (after the fan-out: no VM can use them any more).
//!
//! **Scratch.** A target's build input, source and output images, console log and collection
//! temporaries, all in the job's workspace. Finishing (or dropping) a [`TargetScratch`] deletes
//! them FIRST and only then returns its slot. If the delete doesn't complete (an error, a panic
//! on the blocking pool), the slot's bytes pass to the job, which holds them until its workspace
//! — where every one of these files lives — is gone, and the slot is retired: a later target
//! can't be handed room whose files are still there. With every slot retired, the job's
//! remaining targets fail rather than wait for one.
//!
//! What a target collects is charged to the job's own ledger (`workspace::TargetWrites`), not
//! to its slot: it outlives the target.

use super::workspace::JobDisk;
use crate::build_disk_budget::DiskReservation;
use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A job's build-VM slots (module docs).
pub(super) struct VmPool {
    job: Arc<JobDisk>,
    per_vm: u64,
    slots: Arc<Semaphore>,
    /// Slots not retired.
    live: AtomicUsize,
    /// `live * per_vm` bytes.
    disk: Mutex<DiskReservation>,
}

impl VmPool {
    /// `n` slots of `per_vm` bytes each, covered by `disk` (`n * per_vm` bytes).
    pub(super) fn new(
        job: Arc<JobDisk>,
        disk: DiskReservation,
        per_vm: u64,
        n: usize,
    ) -> Arc<Self> {
        debug_assert_eq!(disk.units(), per_vm * n as u64);
        Arc::new(Self {
            job,
            per_vm,
            slots: Arc::new(Semaphore::new(n)),
            live: AtomicUsize::new(n),
            disk: Mutex::new(disk),
        })
    }

    /// Wait for a free slot (behind the job's own targets only). Refused once every slot is
    /// retired.
    pub(super) async fn acquire(self: &Arc<Self>) -> Result<VmSlot> {
        let permit = self.slots.clone().acquire_owned().await.map_err(|_| {
            anyhow::anyhow!(
                "no build slot is left for this target: an earlier target's build files could \
                 not be deleted"
            )
        })?;
        Ok(VmSlot {
            pool: self.clone(),
            permit: Some(permit),
        })
    }

    /// Retire one slot whose files may still be there: its bytes pass to the job.
    fn retire(&self, permit: OwnedSemaphorePermit) {
        let part = self
            .disk
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .split_off(self.per_vm);
        self.job.absorb(part);
        permit.forget();
        if self.live.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.slots.close();
        }
    }
}

/// One target's hold on a slot of its job's [`VmPool`]; dropping it returns the slot.
pub(super) struct VmSlot {
    pool: Arc<VmPool>,
    permit: Option<OwnedSemaphorePermit>,
}

impl VmSlot {
    /// Bytes this slot covers.
    pub(super) fn bytes(&self) -> u64 {
        self.pool.per_vm
    }

    /// Retire the slot instead of returning it (module docs).
    fn retire(mut self) {
        if let Some(permit) = self.permit.take() {
            self.pool.retire(permit);
        }
    }
}

/// A target's throwaway files, and the slot that covers them (module docs).
pub(super) struct TargetScratch {
    paths: Vec<PathBuf>,
    slot: Option<VmSlot>,
}

impl TargetScratch {
    pub(super) fn new(slot: VmSlot, paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            slot: Some(slot),
        }
    }

    /// One more throwaway file (known only once the VM is named).
    pub(super) fn add(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    /// Bytes the target's slot covers: all its build VM may make the host write.
    pub(super) fn slot_bytes(&self) -> u64 {
        self.slot.as_ref().map_or(0, VmSlot::bytes)
    }

    /// Delete the files on the blocking pool, then return the slot — or retire it if anything
    /// may be left.
    pub(super) async fn finish(mut self) {
        let paths = std::mem::take(&mut self.paths);
        // A panicking delete counts as an incomplete one.
        let deleted = tokio::task::spawn_blocking(move || remove_all(&paths))
            .await
            .unwrap_or(false);
        self.settle(deleted);
    }

    /// After the delete: return the slot (on drop) if it completed, else retire it.
    fn settle(&mut self, deleted: bool) {
        if !deleted && let Some(slot) = self.slot.take() {
            slot.retire();
        }
    }
}

impl Drop for TargetScratch {
    /// Also the path of a cancelled or panicking target: delete inline (rare; correctness over
    /// latency). The slot, unless retired, is returned after this body by field drop.
    fn drop(&mut self) {
        let deleted = remove_all(&self.paths);
        self.settle(deleted);
    }
}

/// Delete `paths`; true if none is left.
fn remove_all(paths: &[PathBuf]) -> bool {
    let mut all = true;
    for p in paths {
        let gone = match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
            Ok(_) => std::fs::remove_file(p),
            Err(_) => continue,
        };
        if let Err(e) = gone {
            tracing::warn!(path = %p.display(), error = %e, "could not delete a build's scratch file");
            all = false;
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_disk_budget::BuildDiskBudget;
    use crate::build_orchestrator::workspace::BLOCK;

    fn root(name: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("jkb-scratch-{name}-{n}"))
    }

    /// A pool of `n` slots of 10 blocks over `budget`, for a job holding 4 blocks.
    fn pool(
        dir: &std::path::Path,
        budget: &BuildDiskBudget,
        n: usize,
    ) -> (Arc<JobDisk>, Arc<VmPool>) {
        let job = JobDisk::for_test_with(dir, budget, 4 * BLOCK, None);
        let disk = budget.reserve_now("t", n as u64 * 10 * BLOCK).unwrap();
        let pool = VmPool::new(job.clone(), disk, 10 * BLOCK, n);
        (job, pool)
    }

    /// The slot's bytes stay reserved until its files are deleted, and the pool's until its
    /// last slot is back and the pool is dropped.
    #[tokio::test]
    async fn files_are_deleted_before_their_slot_is_returned_and_released() {
        let dir = root("ok");
        let budget = BuildDiskBudget::unlimited();
        let (job, pool) = pool(&dir, &budget, 1);
        let ws = job.workspace().to_path_buf();
        std::fs::create_dir_all(ws.join("input/sub")).unwrap();
        std::fs::write(ws.join("out.img"), b"x").unwrap();
        let s = TargetScratch::new(
            pool.acquire().await.unwrap(),
            vec![ws.join("input"), ws.join("out.img"), ws.join("absent")],
        );
        assert_eq!(s.slot_bytes(), 10 * BLOCK);
        s.finish().await;
        assert!(!ws.join("input").exists() && !ws.join("out.img").exists());
        let again = pool.acquire().await.expect("the slot came back");
        assert_eq!(
            budget.held(),
            14 * BLOCK,
            "the pool is held while anyone may use it"
        );
        drop((again, pool));
        assert_eq!(budget.held(), 4 * BLOCK, "released once no VM can use it");
        drop(job);
        assert_eq!(budget.held(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A delete that doesn't complete (an error, or a panic on the blocking pool) leaves files
    /// behind: the slot's bytes pass to the job, held until its workspace is gone, and the slot
    /// is never handed out again; with none left, a waiting target is refused, not stalled.
    #[tokio::test]
    async fn a_delete_that_does_not_complete_retires_the_slot_into_the_job() {
        let dir = root("stuck");
        let budget = BuildDiskBudget::unlimited();
        let (job, pool) = pool(&dir, &budget, 1);
        let mut s = TargetScratch::new(pool.acquire().await.unwrap(), vec![]);
        let waiter = {
            let pool = pool.clone();
            tokio::spawn(async move { pool.acquire().await.map(|_| ()) })
        };
        s.settle(false);
        drop(s);
        let err = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("refused, not left waiting")
            .unwrap()
            .unwrap_err();
        assert!(format!("{err}").contains("could not be deleted"), "{err}");
        drop(pool);
        assert_eq!(job.held(), 14 * BLOCK, "the job holds the slot's bytes");
        assert_eq!(budget.held(), 14 * BLOCK);
        drop(job);
        assert_eq!(budget.held(), 0, "released once the job's trees are gone");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
