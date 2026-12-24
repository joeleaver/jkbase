//! The one way a copy's devices go: [`CopyDevices::remove`]. An orderly end, a dropped value, the
//! sweep, a boot and a server's start all come through here, a leftover once its tables were checked.

use super::*;

/// For a value that is dropped: long enough for udev's look or a reader's last request.
const DROP_WAIT: Duration = Duration::from_millis(100);

impl CopyDevices {
    /// End the frozen view: the copy is read, void or cancelled. Whoever still reads gets `EIO`. The
    /// app isn't touched. The caller holds the VM's lock. Can be called again if it fails.
    pub fn drop_frozen(&self) -> Result<()> {
        self.drop_frozen_by(Instant::now() + CLOSE_WAIT)
    }

    fn drop_frozen_by(&self, until: Instant) -> Result<()> {
        self.void("the frozen view was dropped");
        if let Some(why) = &self.stray {
            return err(why);
        }
        let mut snapshot = self.snapshot();
        if snapshot.is_none() {
            return Ok(());
        }
        drop_view(&self.frozen_name, &self.frozen, &mut snapshot, until)
    }

    /// Remove the live device too; fails while a VM has it open, and can be called again. The caller
    /// holds the VM's lock. Loop B goes when `self` is dropped, or with the VM that moved on to it.
    pub fn remove(&self) -> Result<()> {
        self.remove_within(CLOSE_WAIT)
    }

    /// As [`remove`](Self::remove), waiting only so long for those who have a device open. A frozen
    /// device that stays doesn't keep the live one.
    pub fn remove_within(&self, wait: Duration) -> Result<()> {
        let until = Instant::now() + wait;
        let frozen = self.drop_frozen_by(until);
        if !self.removed.load(Ordering::SeqCst) {
            if dm::lookup(&self.live_name)?.is_some() {
                self.check_live()?;
                remove(&self.live_name, &self.id, until)?;
            }
            self.removed.store(true, Ordering::SeqCst);
        }
        frozen
    }

    /// Whether the live device is gone: no VM is on it, and nothing here is needed any more.
    pub(super) fn is_removed(&self) -> bool {
        self.removed.load(Ordering::SeqCst)
    }
}

impl Drop for CopyDevices {
    fn drop(&mut self) {
        let _ = self.remove_within(DROP_WAIT);
        if let Some((_, area)) = self.snapshot().take() {
            area.keep();
        }
    }
}

/// Swap the frozen device's table for one that fails, remove it, then the area. What is left stays in
/// `snapshot`, for another try.
pub(super) fn drop_view(
    name: &str,
    made: &Target,
    snapshot: &mut Option<(Loop, Area)>,
    until: Instant,
) -> Result<()> {
    // Left by a swap that failed and couldn't be taken back.
    if dm::waiting(name)?.is_some_and(|t| t.kind == "error") {
        dm::clear_waiting(name)?;
    }
    match dm::lookup(name)? {
        None => {}
        Some(d) if d.target == *made => dm::fail(name, d.target.sectors)?,
        // From a call before this one that didn't get to the end.
        Some(d) if d.target.kind == "error" => {}
        d => return err(format!("{name} is not as it was made: {d:?}")),
    }
    remove(name, name, until)?;
    if let Some((c, area)) = snapshot.take() {
        // The loop is ours alone now; only then is the file it writes to deleted.
        if backing(&c.held)? != area.ino {
            area.keep();
            return err("the area's loop is another file's");
        }
        drop(c);
    }
    Ok(())
}

/// Remove a device once its last user has closed it.
pub(super) fn remove(name: &str, scope: &str, until: Instant) -> Result<()> {
    let begun = Instant::now();
    loop {
        match dm::remove(name) {
            Ok(()) => return Ok(()),
            Err(e) if e.raw_os_error() != Some(libc::EBUSY) => {
                return err(format!("{name} can't be removed: {e}"));
            }
            Err(_) if Instant::now() < until => std::thread::sleep(POLL),
            Err(_) => {
                return Err(SubstrateError::DiskInUse {
                    scope: scope.to_string(),
                    by: name.to_string(),
                    waited: begun.elapsed(),
                });
            }
        }
    }
}
