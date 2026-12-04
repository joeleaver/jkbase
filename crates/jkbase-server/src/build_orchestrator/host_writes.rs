//! A job's build-VM slots, and a target's throwaway host files.
//!
//! **Slots.** A job's one disk admission (`job_need`) covers `n` build VMs at once, each up to
//! `per_vm` bytes (its drives, source image, capture allowance and console log). [`VmPool`]
//! holds that part of the reservation and hands it out as `n` uniform slots: a target takes one
//! for its whole run (it also bounds how many targets of the job run at once), so its VM never
//! asks the host-wide budget for anything and never queues behind another tenant: a slot wait
//! is local to the job, behind the job's own targets, each of which finishes without waiting on
//! the disk budget.
//!
//! **Release as soon as no later VM can use a slot.** The pool knows how many of the job's
//! targets have not yet taken a slot (`unstarted`). When a target's files are deleted and its
//! slot comes back, the slot is kept for reuse only if the pool's free slots, counting it,
//! would be no more than `unstarted`; otherwise its bytes go back to the budget at once. Every
//! slot in use comes back too, so free slots past `unstarted` can never be used: at most
//! `unstarted` targets ever take one again, and each finds one free (after every return,
//! `free ≤ unstarted` or the excess is released; each start takes one free slot and one
//! unstarted target together). So a target never waits on a slot that was released, the job
//! keeps its parallelism while it has targets for it, and its slots shrink to none as its last
//! targets finish, not at the end of the fan-out. A slot, once released, is gone: the pool
//! never asks the budget for one again (it holds no budget handle), so this only gives back.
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
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::Notify;

/// A job's build-VM slots (module docs).
pub(super) struct VmPool {
    job: Arc<JobDisk>,
    per_vm: u64,
    state: Mutex<Slots>,
    /// Woken when a slot comes back free, or the last one is retired.
    wake: Notify,
}

struct Slots {
    /// Slots neither released nor retired: `live * per_vm` bytes of `disk`.
    live: usize,
    /// Live slots no target holds.
    free: usize,
    /// The job's targets that have not taken a slot yet.
    unstarted: usize,
    disk: DiskReservation,
}

impl VmPool {
    /// `n` slots of `per_vm` bytes each, covered by `disk` (`n * per_vm` bytes), for a job of
    /// `targets` targets (each takes a slot once).
    pub(super) fn new(
        job: Arc<JobDisk>,
        disk: DiskReservation,
        per_vm: u64,
        n: usize,
        targets: usize,
    ) -> Arc<Self> {
        debug_assert_eq!(disk.units(), per_vm * n as u64);
        Arc::new(Self {
            job,
            per_vm,
            state: Mutex::new(Slots {
                live: n,
                free: n,
                unstarted: targets,
                disk,
            }),
            wake: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Slots> {
        // Every critical section is a few panic-free integer updates.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Wait for a free slot (behind the job's own targets only). Refused once every slot is
    /// retired.
    pub(super) async fn acquire(self: &Arc<Self>) -> Result<VmSlot> {
        loop {
            let notified = self.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut s = self.lock();
                if s.free > 0 {
                    s.free -= 1;
                    s.unstarted = s.unstarted.saturating_sub(1);
                    return Ok(VmSlot {
                        pool: self.clone(),
                        held: true,
                    });
                }
                if s.live == 0 {
                    anyhow::bail!(
                        "no build slot is left for this target: an earlier target's build files \
                         could not be deleted"
                    );
                }
            }
            notified.await;
        }
    }

    /// A slot whose files are deleted: keep it for a target still to start, or release its
    /// bytes if no later VM can use it (module docs).
    fn give_back(&self) {
        let freed = {
            let mut s = self.lock();
            if s.free + 1 > s.unstarted {
                s.live -= 1;
                Some(s.disk.split_off(self.per_vm))
            } else {
                s.free += 1;
                None
            }
        };
        match freed {
            // Dropped outside the lock: it admits the budget's next waiter.
            Some(part) => drop(part),
            None => self.wake.notify_one(),
        }
    }

    /// Retire one slot whose files may still be there: its bytes pass to the job.
    fn retire(&self) {
        let (part, none_left) = {
            let mut s = self.lock();
            s.live -= 1;
            (s.disk.split_off(self.per_vm), s.live == 0)
        };
        self.job.absorb(part);
        if none_left {
            self.wake.notify_waiters();
        }
    }

    /// Bytes the pool still holds.
    #[cfg(test)]
    pub(super) fn held(&self) -> u64 {
        self.lock().disk.units()
    }
}

/// One target's hold on a slot of its job's [`VmPool`]; dropping it gives the slot back.
pub(super) struct VmSlot {
    pool: Arc<VmPool>,
    held: bool,
}

impl VmSlot {
    /// Bytes this slot covers.
    pub(super) fn bytes(&self) -> u64 {
        self.pool.per_vm
    }

    /// Retire the slot instead of giving it back (module docs).
    fn retire(mut self) {
        self.held = false;
        self.pool.retire();
    }
}

impl Drop for VmSlot {
    fn drop(&mut self) {
        if self.held {
            self.pool.give_back();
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

    /// Delete the files on the blocking pool, then give the slot back — or retire it if
    /// anything may be left. True if every file is gone.
    pub(super) async fn finish(mut self) -> bool {
        let paths = std::mem::take(&mut self.paths);
        // A panicking delete counts as an incomplete one.
        let deleted = tokio::task::spawn_blocking(move || remove_all(&paths))
            .await
            .unwrap_or(false);
        self.settle(deleted);
        deleted
    }

    /// After the delete: give the slot back (on drop) if it completed, else retire it.
    fn settle(&mut self, deleted: bool) {
        if !deleted && let Some(slot) = self.slot.take() {
            slot.retire();
        }
    }
}

impl Drop for TargetScratch {
    /// Also the path of a cancelled or panicking target: delete inline (rare; correctness over
    /// latency). The slot, unless retired, is given back after this body by field drop.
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

    /// A pool of `n` slots of 10 blocks over `budget`, for a job of `targets` targets holding
    /// 4 blocks.
    fn pool(
        dir: &std::path::Path,
        budget: &BuildDiskBudget,
        n: usize,
        targets: usize,
    ) -> (Arc<JobDisk>, Arc<VmPool>) {
        let job = JobDisk::for_test_with(dir, budget, 4 * BLOCK, None);
        let disk = budget.reserve_now("t", n as u64 * 10 * BLOCK).unwrap();
        let pool = VmPool::new(job.clone(), disk, 10 * BLOCK, n, targets);
        (job, pool)
    }

    /// The slot's bytes stay reserved until its files are deleted, and kept while a target is
    /// still to start; once none is, they are released.
    #[tokio::test]
    async fn files_are_deleted_before_their_slot_is_returned_and_released() {
        let dir = root("ok");
        let budget = BuildDiskBudget::unlimited();
        let (job, pool) = pool(&dir, &budget, 1, 2);
        let ws = job.workspace().to_path_buf();
        std::fs::create_dir_all(ws.join("input/sub")).unwrap();
        std::fs::write(ws.join("out.img"), b"x").unwrap();
        let s = TargetScratch::new(
            pool.acquire().await.unwrap(),
            vec![ws.join("input"), ws.join("out.img"), ws.join("absent")],
        );
        assert_eq!(s.slot_bytes(), 10 * BLOCK);
        assert!(s.finish().await);
        assert!(!ws.join("input").exists() && !ws.join("out.img").exists());
        let again = pool.acquire().await.expect("the slot came back");
        assert_eq!(
            budget.held(),
            14 * BLOCK,
            "the slot is held while a target may still use it"
        );
        drop(again);
        assert_eq!(budget.held(), 4 * BLOCK, "released once no VM can use it");
        drop(pool);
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
        let (job, pool) = pool(&dir, &budget, 1, 2);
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

    /// A slot coming back is kept only while the job has a target still to start that the free
    /// slots can't cover; past that, its bytes go back to the budget at once (another tenant
    /// can take them), and the pool never asks the budget for a slot again: its later targets
    /// run on the slots it kept.
    #[tokio::test]
    async fn a_slot_no_later_target_can_use_is_released_and_never_taken_again() {
        use crate::build_disk_budget::{DiskSample, FixedProbe};
        let dir = root("release");
        // Exactly the job's 4 blocks and two 10-block slots.
        let budget = BuildDiskBudget::new(
            Arc::new(FixedProbe(Ok(DiskSample {
                free_bytes: 24 * BLOCK,
                reserve_bytes: 0,
            }))),
            std::time::Duration::from_secs(60),
        );
        let (job, pool) = pool(&dir, &budget, 2, 3);
        let scratch = |slot| TargetScratch::new(slot, vec![]);
        let a = scratch(pool.acquire().await.unwrap());
        let b = scratch(pool.acquire().await.unwrap());
        assert!(b.finish().await);
        assert_eq!(
            pool.held(),
            20 * BLOCK,
            "kept: one target is still to start"
        );
        assert!(budget.reserve_now("other", 10 * BLOCK).is_none());
        let c = scratch(pool.acquire().await.unwrap());
        assert_eq!(
            budget.held(),
            24 * BLOCK,
            "the third target ran on the kept slot"
        );
        assert!(a.finish().await);
        assert_eq!(
            pool.held(),
            10 * BLOCK,
            "no target is left to start: released"
        );
        let other = budget
            .reserve_now("other", 10 * BLOCK)
            .expect("another tenant takes the released bytes");
        assert!(c.finish().await);
        assert_eq!(pool.held(), 0);
        assert_eq!(
            budget.held(),
            4 * BLOCK + 10 * BLOCK,
            "the job's files and the other's"
        );
        drop((pool, job, other));
        assert_eq!(budget.held(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
