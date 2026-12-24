//! Whether the guest is owed a write error that we have seen.
//!
//! The kernel tells of a failed write once per open descriptor, and a descriptor opened later misses
//! it if somebody has seen it. Firecracker's own descriptor still has it for the guest's next fsync; a
//! VM moved to another device would lose that, its fsync would succeed, and the write is gone. The
//! kernel's writeback, `sync` and `BLKFLSBUF` don't count as having seen it; only a push of ours does.
//! So one that failed bars every move until the VM is booted anew, in this copy and in later ones.

use super::*;
use crate::page_cache::push;

/// A mark beside the VM's records. It is there **before** each push and goes when the push succeeded,
/// so that a server that dies between the error and noting it leaves the VM in doubt.
#[derive(Debug, Clone)]
pub struct Doubt {
    path: PathBuf,
    owner: String,
}

impl Doubt {
    /// `owner` tells this run of the VM from any other: another's mark says nothing about it.
    pub fn new(path: impl Into<PathBuf>, owner: &str) -> Self {
        Self {
            path: path.into(),
            owner: format!("{owner}\n"),
        }
    }

    /// An error if this VM may be owed a write error, or if nobody can tell.
    pub fn check(&self) -> Result<()> {
        match std::fs::read_to_string(&self.path) {
            // Whole, and another's. Half a mark may be this VM's.
            Ok(mark) if mark.ends_with('\n') && mark != self.owner => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(SubstrateError::WriteLost("an earlier push failed".into())),
            Err(e) => Err(e.into()),
        }
    }

    /// Push down what is unwritten on `dev`, the device the VM is on.
    pub(super) fn push(&self, dev: &File) -> Result<()> {
        self.check()?;
        if let Err(e) = std::fs::write(&self.path, &self.owner) {
            // Nothing was pushed, so there is no doubt. A full disk leaves an empty file.
            let _ = std::fs::remove_file(&self.path);
            return Err(e.into());
        }
        push(dev).map_err(|e| SubstrateError::WriteLost(e.to_string()))?;
        std::fs::remove_file(&self.path)?;
        Ok(())
    }
}
