//! A target's throwaway host files and the build VM's disk reservation that covers them
//! (`admission`): its build input, source and output images, console log and collection
//! temporaries, all in the job's workspace. Finishing (or dropping) a [`TargetScratch`] deletes
//! them FIRST and only then releases the reservation. If the delete doesn't complete (an error,
//! a panic on the blocking pool), the reservation passes to the job, which holds it until its
//! workspace — where every one of these files lives — is gone.
//!
//! The VM's collection allowance is not held here: collection splits it off into the target's
//! `workspace::TargetWrites`, and what it writes outlives the target in the job's ledger.

use super::workspace::JobDisk;
use crate::build_disk_budget::DiskReservation;
use std::path::PathBuf;
use std::sync::Arc;

pub(super) struct TargetScratch {
    job: Arc<JobDisk>,
    paths: Vec<PathBuf>,
    disk: Option<DiskReservation>,
}

impl TargetScratch {
    pub(super) fn new(job: Arc<JobDisk>, paths: Vec<PathBuf>) -> Self {
        Self {
            job,
            paths,
            disk: None,
        }
    }

    /// One more throwaway file (known only once the VM is named).
    pub(super) fn add(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    /// Hold the build VM's disk reservation until its files are gone.
    pub(super) fn hold(&mut self, disk: DiskReservation) {
        self.disk = Some(disk);
    }

    /// Split `bytes` (the collection allowance) off the held reservation.
    pub(super) fn split_off(&mut self, bytes: u64) -> Option<DiskReservation> {
        self.disk.as_mut().map(|d| d.split_off(bytes))
    }

    /// Delete the files on the blocking pool, then release the reservation — or hand it to the
    /// job if anything may be left.
    pub(super) async fn finish(mut self) {
        let paths = std::mem::take(&mut self.paths);
        // A panicking delete counts as an incomplete one.
        let deleted = tokio::task::spawn_blocking(move || remove_all(&paths))
            .await
            .unwrap_or(false);
        self.settle(deleted);
    }

    /// After the delete: release the reservation (on drop) if it completed, else pass it to the
    /// job.
    fn settle(&mut self, deleted: bool) {
        if !deleted && let Some(disk) = self.disk.take() {
            self.job.absorb(disk);
        }
    }
}

impl Drop for TargetScratch {
    /// Also the path of a cancelled or panicking target: delete inline (rare; correctness over
    /// latency). `disk`, unless handed to the job, is released after this body by field drop.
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

    #[tokio::test]
    async fn files_are_deleted_before_the_reservation_is_released() {
        let dir = root("ok");
        let job = JobDisk::for_test(&dir);
        let ws = job.workspace().to_path_buf();
        std::fs::create_dir_all(ws.join("input/sub")).unwrap();
        std::fs::write(ws.join("out.img"), b"x").unwrap();
        let budget = BuildDiskBudget::unlimited();
        let mut s = TargetScratch::new(
            job.clone(),
            vec![ws.join("input"), ws.join("out.img"), ws.join("absent")],
        );
        s.hold(budget.reserve_now("t", 10 * BLOCK).unwrap());
        let allowance = s.split_off(3 * BLOCK).unwrap();
        let before = job.held();
        s.finish().await;
        assert!(!ws.join("input").exists() && !ws.join("out.img").exists());
        assert_eq!(
            allowance.units(),
            3 * BLOCK,
            "the split part outlives the target"
        );
        assert_eq!(budget.held(), 3 * BLOCK, "the rest was released");
        assert_eq!(job.held(), before, "nothing passed to the job");
        drop(allowance);
        drop(job);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A delete that doesn't complete (an error, or a panic on the blocking pool) leaves files
    /// behind: the reservation must not be released, so the job takes it until its workspace is
    /// gone.
    #[tokio::test]
    async fn a_delete_that_does_not_complete_hands_the_reservation_to_the_job() {
        let dir = root("stuck");
        let job = JobDisk::for_test(&dir);
        let budget = BuildDiskBudget::unlimited();
        let mut s = TargetScratch::new(job.clone(), vec![]);
        s.hold(budget.reserve_now("t", 10 * BLOCK).unwrap());
        let before = job.held();
        s.settle(false);
        drop(s);
        assert_eq!(budget.held(), 10 * BLOCK, "still held");
        assert_eq!(job.held(), before + 10 * BLOCK, "by the job");
        drop(job);
        assert_eq!(budget.held(), 0, "released once the job's trees are gone");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
