//! The one way a copy's devices go: [`CopyDevices::remove`]. An orderly end, a dropped value, the
//! sweep and a boot all come through here, a leftover once its tables were checked.
//!
//! Only the live device is waited for: a VM that writes may have it open. A frozen device can write to
//! no disk, and once its table is the failing one it holds nothing either. So whoever keeps it open
//! holds up nobody, and the sweep removes it later.

use super::*;

/// For the swap of a frozen device's table, which waits for the reads in flight.
const SWAP_WAIT: Duration = Duration::from_secs(1);
/// For a value that is dropped, or a reader's last close: long enough for udev's look.
const DROP_WAIT: Duration = Duration::from_millis(100);

impl CopyDevices {
    /// End the frozen view: the copy is read, void or cancelled. Whoever still reads gets `EIO`. The
    /// app isn't touched. The caller holds the VM's lock. An error if the device stays, perhaps only
    /// because a reader keeps it open: that hinders neither the way back nor a boot.
    pub fn drop_frozen(&self) -> Result<()> {
        self.drop_frozen_by(Instant::now() + DROP_WAIT)
    }

    /// Void the frozen view and drop it, for a VM that is to write past it: `Ok` only once nobody can
    /// read it any more. Reads in flight are waited for, `wait` at most. That somebody still has the
    /// device open is no error.
    pub fn end_view(&self, wait: Duration) -> Result<()> {
        let until = Instant::now() + wait;
        loop {
            let dropped = self.drop_frozen_by(Instant::now());
            if self.snapshot().is_none() {
                return Ok(());
            }
            if Instant::now() >= until {
                return dropped.and_then(|()| err("the frozen view is still there"));
            }
            std::thread::sleep(POLL);
        }
    }

    fn drop_frozen_by(&self, until: Instant) -> Result<()> {
        self.void("the frozen view was dropped");
        if let Some(why) = &self.stray {
            return err(why);
        }
        drop_view(&self.frozen_name, &self.frozen, &mut self.snapshot(), until)
    }

    /// Remove the live device too; fails while a VM has it open, and can be called again. The caller
    /// holds the VM's lock. Loop B goes when `self` is dropped, or with the VM that moved on to it.
    pub fn remove(&self) -> Result<()> {
        self.remove_within(CLOSE_WAIT)
    }

    /// As [`remove`](Self::remove), waiting only so long for those who have the live device open, and
    /// for nobody who has the frozen one. That one staying is an error too, once the live one is gone.
    pub fn remove_within(&self, wait: Duration) -> Result<()> {
        let frozen = self.drop_frozen_by(Instant::now());
        if !self.removed.load(Ordering::SeqCst) {
            if dm::lookup(&self.live_name)?.is_some() {
                self.check_live()?;
                remove(&self.live_name, &self.id, Instant::now() + wait)?;
            }
            self.removed.store(true, Ordering::SeqCst);
        }
        frozen
    }

    /// As [`remove_within`](Self::remove_within), for whoever needs the disk: a frozen device that
    /// stays is no error.
    pub(super) fn free_disk(&self, wait: Duration) -> Result<()> {
        match self.remove_within(wait) {
            Err(e) if !self.is_removed() => Err(e),
            _ => Ok(()),
        }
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

/// Swap the frozen device's table for one that fails, delete the area, which nothing uses from then
/// on, and remove the device. `under` is what is under a view that isn't dropped yet, and stays for
/// another try if the swap fails.
pub(super) fn drop_view(
    name: &str,
    made: &Target,
    under: &mut Option<Under>,
    until: Instant,
) -> Result<()> {
    // Left by a swap that failed and couldn't be taken back.
    if dm::waiting(name)?.is_some_and(|t| t.kind == "error") {
        dm::clear_waiting(name)?;
    }
    match dm::lookup(name)? {
        None => {}
        // From a call before this one that didn't get to the end.
        Some(d) if d.target.kind == "error" => {}
        // Not this view's, which is gone.
        Some(_) if under.is_none() => return Ok(()),
        Some(d) if d.target == *made => fail(name, d.target.sectors)?,
        d => return err(format!("{name} is not as it was made: {d:?}")),
    }
    if let Some((c, area)) = under.take()
        && let Some(c) = c
    {
        // The loop is ours alone now; only then is the file it writes to deleted.
        if backing(&c.held)? != area.ino {
            area.keep();
            return err("the area's loop is another file's");
        }
        drop(c);
    }
    remove(name, name, until)
}

/// [`dm::fail`], waited for only so long: on a disk that hangs so do the reads in flight, and whoever
/// calls holds the VM's lock. The swap then still comes, by itself.
fn fail(name: &str, sectors: u64) -> Result<()> {
    let (tell, done) = std::sync::mpsc::channel();
    let view = name.to_string();
    std::thread::Builder::new().spawn(move || tell.send(dm::fail(&view, sectors)))?;
    done.recv_timeout(SWAP_WAIT).unwrap_or_else(|_| {
        Err(SubstrateError::DiskInUse {
            scope: name.to_string(),
            by: "reads in flight".to_string(),
            waited: SWAP_WAIT,
        })
    })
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
