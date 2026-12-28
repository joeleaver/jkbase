//! The disk of a VM that falls asleep while it is copied (docs/disk-backups-design.md, "Apps that go to
//! sleep or are asleep").
//!
//! In the sleep's pause the VM goes from the copy's live device on to loop B, so that its snapshot
//! names a loop as always and the copy reads on. If it gets up after all, it would write past the
//! frozen view from its first write on: so before it runs the copy is void and the view gone, or it
//! doesn't run. Called off before it was told to switch, it is on the live device still, and the copy
//! goes on.
//!
//! All of it under the VM's lock, so the copy's devices neither come nor go meanwhile.

use crate::disk_moves::{LEAVING, doubt, may_move};
use crate::platform::PlatformState;
use crate::sleeps::{Calls, GRACE, StopOnDrop, off_runtime};
use anyhow::{Context, Result, bail};
use jkbase_orch::vm::{FcProcess, VmInstance};
use jkbase_substrate::disk_copy::{Copies, Doubt, has_open};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::time::timeout;

/// How long the paused VM's last pages may take to be written down. It then runs on and sleeps later,
/// with less left to write: most was written ahead of the pause. A visitor ends the wait at once; for
/// anybody else who waits it ends before their [`GRACE`] does, so it alone never costs a VM its memory.
/// But one that must stop is killed instead, and boots cold with all its confirmed writes.
const LEAVE_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
const _: () = assert!(LEAVE_WITHIN.as_secs() < GRACE.as_secs());
/// How long the reads in flight may keep a VM that gets up from running. It is killed then.
const VIEW_GOES_WITHIN: Duration = Duration::from_secs(10);

/// What a sleep does to the copy of its VM's disk. A trait for the tests, which have no devices.
pub(crate) trait Copied: Send + Sync {
    /// VM paused: if it is on the live device, push that down and name the loop to go to. Blocks, and
    /// may outlive its caller, who then sets `given_up`: so it notes nothing about where the VM is.
    fn leave(&self, given_up: Arc<AtomicBool>, until: Instant) -> Result<Option<PathBuf>>;
    /// [`Copies::on_loop`].
    fn on_loop(&self, may_be: bool);
    /// The copy is worth nothing from here on. Waits for nobody.
    fn void(&self);
    /// Then: nobody can read the view any more. Blocks.
    fn end_view(&self) -> Result<()>;
    /// The VM can never leave the live device: its guest is owed a write error, which would be lost.
    /// Blocks.
    fn is_stuck(&self) -> bool;
}

/// The copy of `id`'s disk, whose VM is `fc`.
struct Devices {
    copies: Copies,
    id: String,
    fc: FcProcess,
}

impl Devices {
    fn doubt(&self) -> Doubt {
        doubt(self.fc.pid, self.fc.starttime)
    }
}

impl Copied for Devices {
    fn leave(&self, given_up: Arc<AtomicBool>, until: Instant) -> Result<Option<PathBuf>> {
        let Some(d) = self.copies.devices(&self.id) else {
            return Ok(None);
        };
        if !has_open(self.fc.pid, d.node())? {
            return Ok(None);
        }
        // A planned restart waits for this one too: cut off, it would leave its mark on a VM that runs on.
        let _going = may_move()?;
        let doubt = self.doubt().stopped_by(&LEAVING);
        let doubt = doubt.unless(given_up.clone()).until(until);
        let begun = Instant::now();
        d.asleep(&doubt)?.ready()?;
        // Before a jail's node names it. The live device is let go of by the sweep, or with the dead VM.
        // This thread may come here after that VM's end, which closed all that was held.
        self.copies
            .pin_loop_unless(&self.id, d.loop_dev(), &given_up)?;
        // The VM is paused: this adds to how long its sleep takes.
        let ms = begun.elapsed().as_millis();
        tracing::info!(project = %self.id, ms, "going to sleep off a copy's live device");
        Ok(Some(d.loop_dev().to_path_buf()))
    }

    fn on_loop(&self, may_be: bool) {
        self.copies.on_loop(&self.id, may_be);
    }

    fn void(&self) {
        self.copies.void_for_run(&self.id);
    }

    fn end_view(&self) -> Result<()> {
        match self.copies.devices(&self.id) {
            Some(d) => Ok(d.end_view(VIEW_GOES_WITHIN)?),
            None => Ok(()),
        }
    }

    fn is_stuck(&self) -> bool {
        let on_live = |d: &std::path::Path| has_open(self.fc.pid, d).unwrap_or(false);
        let copy = self.copies.devices(&self.id);
        copy.is_some_and(|d| on_live(d.node())) && self.doubt().is_lasting()
    }
}

/// A VM falling asleep whose disk is in a copy.
pub(crate) struct Sleeper {
    copied: Arc<dyn Copied>,
    /// The VM was told to go to loop B, or was about to be. Without an answer it counts as gone there.
    switched: AtomicBool,
}

impl Sleeper {
    /// `None` if nothing of a copy is on the disk: such a sleep has nothing to do with this.
    pub(crate) fn of(plat: &PlatformState, id: &str, vm: Option<&VmInstance>) -> Option<Self> {
        #[cfg(test)]
        if let Some(copied) = plat.sleeps.copied_in_test.clone() {
            return Some(Self::new(copied));
        }
        let copies = plat.data_disk.copies_of(id)?;
        copies.devices(id)?;
        Some(Self::new(Arc::new(Devices {
            copies: copies.clone(),
            id: id.to_string(),
            fc: vm?.process()?,
        })))
    }

    fn new(copied: Arc<dyn Copied>) -> Self {
        Self {
            copied,
            switched: AtomicBool::new(false),
        }
    }

    /// Whether the VM can only be stopped, not snapshotted, as it can't leave the live device.
    pub(crate) async fn is_stuck(&self) -> bool {
        let copied = self.copied.clone();
        match off_runtime(move || copied.is_stuck()) {
            Ok(answer) => answer.await.unwrap_or(false),
            Err(_) => false,
        }
    }

    /// In the sleep's pause, before the snapshot: off the live device, if the VM is on it. After an
    /// error it may be on either.
    pub(crate) async fn switch(&self, vm: &VmInstance, calls: &Calls) -> Result<()> {
        let dev = tokio::select! {
            biased;
            () = calls.wanted() => bail!("wanted again"),
            dev = self.leave() => dev.context("leaving a copy's live device")?,
        };
        let Some(dev) = dev else {
            return Ok(());
        };
        // Both before the request is sent, and here rather than on the thread above, which may still
        // be at it when the VM runs again.
        self.switched.store(true, Ordering::SeqCst);
        self.copied.on_loop(true);
        // What waits in the guest's queue is not done in the pause: Firecracker's API adapter keeps its
        // event loop to itself until the resume (v1.15.1, `ApiServerAdapter::process`), and the queue is
        // served only from there. So nothing is written past the view.
        vm.move_data_drive(&dev).await
    }

    async fn leave(&self) -> Result<Option<PathBuf>> {
        let (_guard, given_up) = StopOnDrop::new();
        let (copied, until) = (self.copied.clone(), Instant::now() + LEAVE_WITHIN);
        let left = off_runtime(move || copied.leave(given_up, until))?;
        timeout(LEAVE_WITHIN, left)
            .await
            .context("the disk is too slow")?
            .context("it panicked")?
    }

    /// Before the VM is resumed. An error means that it must not be.
    pub(crate) async fn before_it_runs(&self) -> Result<()> {
        if !self.switched.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.copied.void();
        let copied = self.copied.clone();
        off_runtime(move || copied.end_view())?
            .await
            .context("it panicked")?
            .context("the frozen view of its disk stays")
    }

    /// The VM is dead: a copy may read on, and the next boot use its device.
    pub(crate) fn dead(&self) {
        self.copied.on_loop(false);
    }
}
