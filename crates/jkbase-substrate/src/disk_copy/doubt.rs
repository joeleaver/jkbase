//! Whether the guest is owed a write error that we have seen.
//!
//! The kernel tells of a failed write once per open descriptor, and a descriptor opened later misses
//! it if somebody has seen it. Firecracker's own descriptor still has it for the guest's next fsync; a
//! VM moved to another device would lose that, its fsync would succeed, and the write is gone. The
//! kernel's writeback, `sync` and `BLKFLSBUF` don't count as having seen it; only a push of ours does.
//! So one that failed bars every move until the VM is booted anew, in this copy and in later ones.

use super::*;
use crate::page_cache::{push, push_until};

/// A mark, which is a file that exists. It is there **before** each push and goes when the push
/// succeeded, so that a server that dies between the error and noting it leaves the VM in doubt.
///
/// It is named for one run of the VM, so another's says nothing about it and none can be half
/// written. It belongs on a tmpfs: a pause then waits for no journal, and no mark outlives the host.
#[derive(Debug, Clone)]
pub struct Doubt {
    path: PathBuf,
    stop: Option<&'static AtomicBool>,
    until: Option<Instant>,
}

impl Doubt {
    /// `run` tells this run of the VM from any other on this host.
    pub fn new(marks: impl Into<PathBuf>, run: &str) -> Self {
        let mut path = marks.into().into_os_string();
        path.push(format!("-{run}"));
        Self {
            path: path.into(),
            stop: None,
            until: None,
        }
    }

    /// A push outside a pause, which can take long, ends once `stop` is set: a server that goes
    /// down in the middle of one would leave the mark.
    pub fn stopped_by(mut self, stop: &'static AtomicBool) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Such a push also ends at `until`, for whoever holds the VM's lock and can come again: what is
    /// written by then needn't be the next time.
    pub fn until(mut self, until: Instant) -> Self {
        self.until = Some(until);
        self
    }

    /// An error if this VM may be owed a write error, or if nobody can tell.
    pub fn check(&self) -> Result<()> {
        match self.path.try_exists() {
            Ok(false) => Ok(()),
            Ok(true) => Err(SubstrateError::WriteLost("an earlier push failed".into())),
            Err(e) => Err(e.into()),
        }
    }

    /// Push down what is unwritten on `dev`, the device the VM is on.
    pub(super) fn push(&self, dev: &File) -> Result<()> {
        self.marked(|| push(dev).map(|()| true))
    }

    /// The same before the pause, so that little is left for it.
    pub(super) fn push_ahead(&self, dev: &File) -> Result<()> {
        let stop = || {
            self.stop.is_some_and(|s| s.load(Ordering::SeqCst))
                || self.until.is_some_and(|u| Instant::now() >= u)
        };
        let bytes = sectors(dev)? * 512;
        self.marked(|| push_until(dev, bytes, stop))
    }

    /// `push` says whether it got to the end; an error if it failed.
    pub(super) fn marked(&self, push: impl FnOnce() -> std::io::Result<bool>) -> Result<()> {
        self.check()?;
        File::create(&self.path)?;
        let whole = push().map_err(|e| SubstrateError::WriteLost(e.to_string()))?;
        std::fs::remove_file(&self.path)?;
        if !whole {
            return err("the push was stopped: its time is over, or the server is going down");
        }
        Ok(())
    }
}
