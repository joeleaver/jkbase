//! Whether the guest is owed a write error that we have seen.
//!
//! The kernel tells of a failed write once per open descriptor, and a descriptor opened later misses
//! it if somebody has seen it. Firecracker's own descriptor still has it for the guest's next fsync; a
//! VM moved to another device would lose that, its fsync would succeed, and the write is gone. The
//! kernel's writeback, `sync` and `BLKFLSBUF` don't count as having seen it; only a push of ours does.
//! So one that failed bars every move until the VM is booted anew, in this copy and in later ones.

use super::*;
use crate::page_cache::{push, push_until};
use std::collections::BTreeSet;

/// The marks of the pushes going on in this process, so that they aren't taken for those of failed ones.
/// Locked for each mark's coming and going.
static PUSHING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn pushing() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    PUSHING.lock().unwrap_or_else(|e| e.into_inner())
}

/// A mark, which is a file that exists. It is there **before** each push and goes when the push
/// succeeded, so that a server that dies between the error and noting it leaves the VM in doubt.
///
/// It is named for one run of the VM, so another's says nothing about it and none can be half
/// written. It belongs on a tmpfs: a pause then waits for no journal, and no mark outlives the host.
///
/// Nobody can tell a failed push's mark from that of one cut off by its server's death. Both stay as
/// long as the VM runs, which costs a healthy one its copies until it boots anew, and no write.
#[derive(Debug, Clone)]
pub struct Doubt {
    path: PathBuf,
    stop: Option<&'static AtomicBool>,
    given_up: Option<Arc<AtomicBool>>,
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
            given_up: None,
            until: None,
        }
    }

    /// A push outside a pause, which can take long, ends once `stop` is set: a server that goes
    /// down in the middle of one would leave the mark.
    pub fn stopped_by(mut self, stop: &'static AtomicBool) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Such a push also ends once `given_up` is set: nobody waits for the move any more.
    pub fn unless(mut self, given_up: Arc<AtomicBool>) -> Self {
        self.given_up = Some(given_up);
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
            Ok(true) => Err(SubstrateError::WriteLost(
                "an earlier push failed, or one goes on".into(),
            )),
            Err(e) => Err(e.into()),
        }
    }

    /// Whether this VM may be owed a write error for good: [`check`](Self::check) fails, and not only
    /// because a push is going on.
    pub fn is_lasting(&self) -> bool {
        let now = pushing();
        self.check().is_err() && !now.contains(&self.path)
    }

    /// Whether to go on with a move that waits for something other than a push.
    pub(super) fn go_on(&self) -> Result<()> {
        match self.is_over() {
            true => err("the move was given up, or its time is over"),
            false => Ok(()),
        }
    }

    /// `most`, or what is left of the move's time if that is less.
    pub(super) fn at_most(&self, most: Duration) -> Duration {
        let left = |u: Instant| u.saturating_duration_since(Instant::now());
        self.until.map_or(most, |u| most.min(left(u)))
    }

    fn is_over(&self) -> bool {
        self.stop.is_some_and(|s| s.load(Ordering::SeqCst))
            || (self.given_up.as_ref()).is_some_and(|g| g.load(Ordering::SeqCst))
            || self.until.is_some_and(|u| Instant::now() >= u)
    }

    /// Push down what is unwritten on `dev`, the device the VM is on.
    pub(super) fn push(&self, dev: &File) -> Result<()> {
        self.marked(|| push(dev).map(|()| true))
    }

    /// The same before the pause, so that little is left for it.
    pub(super) fn push_ahead(&self, dev: &File) -> Result<()> {
        let bytes = sectors(dev)? * 512;
        self.marked(|| push_until(dev, bytes, || self.is_over()))
    }

    /// `push` says whether it got to the end; an error if it failed. For everybody who writes the VM's
    /// pages down through a descriptor of their own. One at a time, as another's end would take the
    /// mark: [`SubstrateError::PushGoesOn`] if one is at work here.
    pub fn marked(&self, push: impl FnOnce() -> std::io::Result<bool>) -> Result<()> {
        {
            let mut now = pushing();
            if now.contains(&self.path) {
                return Err(SubstrateError::PushGoesOn);
            }
            self.check()?;
            File::create_new(&self.path)?;
            now.insert(self.path.clone());
        }
        let pushed = push();
        let whole = {
            let mut now = pushing();
            now.remove(&self.path);
            let whole = pushed.map_err(|e| SubstrateError::WriteLost(e.to_string()))?;
            std::fs::remove_file(&self.path)?;
            whole
        };
        if !whole {
            return err("the push was stopped: its time is over, or the server is going down");
        }
        Ok(())
    }
}
