//! What one target writes to the host disk, bounded by its build-disk reservation
//! (`admission`): a [`WriteLimit`] every collection write is checked against BEFORE it happens,
//! and a [`TargetScratch`] that deletes the target's throwaway files before its reservation is
//! released, so no guest-sized byte is ever on disk unreserved.

use crate::build_disk_budget::{DiskReservation, gib};
use anyhow::{Result, bail};
use std::path::PathBuf;

/// The allocation unit charged per file: a file costs whole blocks, an empty one (or a
/// directory, a link) still one.
pub(super) const BLOCK: u64 = 4096;

/// What a file of `len` bytes may allocate on the host: whole blocks, at least one.
pub(super) fn file_cost(len: u64) -> u64 {
    len.div_ceil(BLOCK).max(1).saturating_mul(BLOCK)
}

/// Host bytes one target's collection may still write: the collection allowance its disk
/// reservation holds. Every write out of the guest's output (a dump, an untarred entry, a
/// precompiled module) is bounded by what is left BEFORE it is written, and charged.
#[derive(Debug)]
pub(super) struct WriteLimit {
    limit: u64,
    charged: u64,
}

impl WriteLimit {
    pub(super) fn new(limit: u64) -> Self {
        Self { limit, charged: 0 }
    }

    /// Bytes still unwritten.
    pub(super) fn left(&self) -> u64 {
        self.limit - self.charged
    }

    /// The largest single file that may still be written: what is left, in whole blocks, so
    /// its [`file_cost`] can be charged after.
    pub(super) fn file_cap(&self) -> u64 {
        self.left() / BLOCK * BLOCK
    }

    /// Charge `bytes` for `what`; past the limit, nothing is charged and the target fails.
    pub(super) fn charge(&mut self, bytes: u64, what: &str) -> Result<()> {
        if bytes > self.left() {
            bail!(
                "{what} would take this build's collected output past its {} limit (the size \
                 of its output drive)",
                gib(self.limit)
            );
        }
        self.charged += bytes;
        Ok(())
    }

    /// Bytes charged so far.
    pub(super) fn charged(&self) -> u64 {
        self.charged
    }
}

/// A target's throwaway host files (its build input, source and output images, collection
/// temporaries) and the build disk reserved for them. Finishing (or dropping) it deletes the
/// files FIRST and only then releases the reservation, so nothing it covered is ever on disk
/// unreserved. What the target keeps (its artifacts in the staged deployment) is split off
/// with [`TargetScratch::keep`] and held by the job instead.
pub(super) struct TargetScratch {
    paths: Vec<PathBuf>,
    disk: Option<DiskReservation>,
}

impl TargetScratch {
    pub(super) fn new(paths: Vec<PathBuf>) -> Self {
        Self { paths, disk: None }
    }

    /// Hold the target's build-disk reservation until its files are gone.
    pub(super) fn hold(&mut self, disk: DiskReservation) {
        self.disk = Some(disk);
    }

    /// Split `bytes` off the held reservation for artifacts that outlive the target.
    pub(super) fn keep(&mut self, bytes: u64) -> Option<DiskReservation> {
        self.disk.as_mut().map(|d| d.split_off(bytes))
    }

    /// Delete the files on the blocking pool, then release the reservation.
    pub(super) async fn finish(mut self) {
        let paths = std::mem::take(&mut self.paths);
        // Even a panicking delete returns here before the reservation is released (on drop of
        // `self`); whatever it left, the job's workspace cleanup takes.
        let _ = tokio::task::spawn_blocking(move || remove_all(&paths)).await;
    }
}

impl Drop for TargetScratch {
    /// Also the path of a cancelled or panicking target: delete inline (rare; correctness over
    /// latency). `disk` is released after this body, by field drop.
    fn drop(&mut self) {
        remove_all(&self.paths);
    }
}

fn remove_all(paths: &[PathBuf]) {
    for p in paths {
        let gone = match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
            Ok(_) => std::fs::remove_file(p),
            Err(_) => continue,
        };
        if let Err(e) = gone {
            tracing::warn!(path = %p.display(), error = %e, "could not delete a build's scratch file");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_disk_budget::BuildDiskBudget;

    #[test]
    fn a_write_is_refused_before_it_passes_the_limit() {
        let mut l = WriteLimit::new(3 * BLOCK + 10);
        assert_eq!(l.file_cap(), 3 * BLOCK, "whole blocks only");
        l.charge(file_cost(1), "a").unwrap();
        assert_eq!(l.left(), 2 * BLOCK + 10);
        assert!(l.charge(3 * BLOCK, "the big one").is_err());
        assert_eq!(l.charged(), BLOCK, "a refused charge charges nothing");
        assert_eq!(file_cost(0), BLOCK);
        assert_eq!(file_cost(BLOCK + 1), 2 * BLOCK);
    }

    #[tokio::test]
    async fn files_are_deleted_before_the_reservation_is_released() {
        let dir = std::env::temp_dir().join(format!("jkb-scratch-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("input/sub")).unwrap();
        std::fs::write(dir.join("out.img"), b"x").unwrap();
        let budget = BuildDiskBudget::unlimited();
        let paths = vec![dir.join("input"), dir.join("out.img"), dir.join("absent")];
        let mut s = TargetScratch::new(paths);
        s.hold(budget.reserve("t", 10 * BLOCK).await.unwrap());
        let kept = s.keep(3 * BLOCK).unwrap();
        s.finish().await;
        assert!(!dir.join("input").exists() && !dir.join("out.img").exists());
        assert_eq!(kept.units(), 3 * BLOCK, "the kept part outlives the target");
        drop(kept);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
