//! Where a jailed VM's snapshots are written: in RAM, or straight to the disk.

use super::ram::{self, Raised};
use super::{Jail, SNAP_OUT, remove_if_there};
use crate::vm::snapshot::Room;
use anyhow::{Context, Result};
use std::path::Path;
use std::sync::PoisonError;

impl Jail {
    /// Whether a snapshot can go into RAM now: not while the last one's is still read or given back.
    pub(in crate::vm) fn ram_is_free(&self) -> bool {
        self.ram
            .as_ref()
            .is_some_and(|r| r.files.try_lock().is_ok())
    }

    /// The guest's memory in bytes, if this jail has RAM for a snapshot of it.
    pub(in crate::vm) fn guest_mem(&self) -> Option<u64> {
        self.ram.as_ref()?.guest
    }

    /// Ready the RAM for a snapshot, and raise the limits for it.
    pub(in crate::vm) async fn raise(&self, room: Room) -> Result<Unfinished<'_>> {
        let ram = self.ram.as_ref();
        let ram = ram.context("this jail takes no snapshot in RAM")?;
        let files = ram.files.clone().try_lock_owned();
        let files = files.context("the RAM of the last snapshot is still in use")?;
        let leaf = self.layout.cgroup_dir.clone();
        let limits = [
            ("memory.max", self.config.memory_max_bytes),
            ("memory.swap.max", self.config.swap_max_bytes),
        ];
        let raised = move || Raised::new(files, &leaf, limits, room);
        let raised = tokio::task::spawn_blocking(raised).await??;
        Ok(Unfinished {
            jail: self,
            raised: Some(raised),
        })
    }

    /// Firecracker answered something else, or is dead: it writes no snapshot any more, so what one that
    /// was given up still holds can go.
    pub(in crate::vm) fn snapshot_is_over(&self) {
        let left = self.unfinished.lock();
        drop(left.unwrap_or_else(PoisonError::into_inner).take());
    }

    /// Where Firecracker writes a snapshot: state and memory, by their paths in the chroot.
    pub(in crate::vm) const SNAPSHOT: (&str, &str) = SNAP_OUT;

    /// The same in RAM.
    pub(in crate::vm) const SNAPSHOT_IN_RAM: (&str, &str) = ram::INSIDE;

    /// The memory of the one on the disk, by its path outside.
    pub(in crate::vm) fn memory_file(&self) -> &Path {
        &self.next.1
    }

    /// Put the finished snapshot into `dir`, `mem` before `snapshot`, so the second is there only
    /// with the memory it belongs to. Links, so that the VM can go on and be snapshotted again.
    /// That one writes into the same files, so this one is good only once the VM is dead, and
    /// worthless if it goes on.
    pub(in crate::vm) fn keep_snapshot(&self, dir: &Path) -> Result<()> {
        // Never an older snapshot next to this memory.
        for name in ["snapshot", "mem"] {
            remove_if_there(&dir.join(name))?;
        }
        for (from, name) in [(&self.next.1, "mem"), (&self.next.0, "snapshot")] {
            std::fs::hard_link(from, dir.join(name))
                .with_context(|| format!("keep the snapshot's {name}"))?;
        }
        Ok(())
    }
}

/// A snapshot that Firecracker may still be writing. Dropped as such, the caller having given up, it is
/// kept with its RAM and its raised limits until [`Jail::snapshot_is_over`]: Firecracker doesn't stop,
/// and what it writes into emptied files under the VM's usual limits would get the VM killed.
pub(in crate::vm) struct Unfinished<'a> {
    jail: &'a Jail,
    /// `None` only on its way out.
    raised: Option<Raised>,
}

impl Unfinished<'_> {
    pub(in crate::vm) fn written(&self) -> u64 {
        self.raised.as_ref().map_or(0, Raised::written)
    }

    /// Firecracker said that it is done, well or not.
    pub(in crate::vm) fn done(mut self) -> Raised {
        self.raised.take().expect("it is taken only here")
    }
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if let Some(raised) = self.raised.take() {
            let left = self.jail.unfinished.lock();
            *left.unwrap_or_else(PoisonError::into_inner) = Some(raised);
        }
    }
}

#[cfg(test)]
#[path = "snapshots_tests.rs"]
mod tests;
