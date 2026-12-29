//! Making a disk that is to be replaced nobody's: its project's one VM is ended, and the loop devices
//! that were its are unbound. No other VM is touched, and nothing without `--replace`.
//!
//! VMs outlive their server, and a loop outlives a VM that no server saw die. The control store, held
//! open by the command from start to end, keeps a server from starting meanwhile: it opens the store
//! before it touches any VM.
//!
//! **Order.** First [`Holders::look`], which changes nothing, once before the copy is fetched and once
//! after: whatever can refuse has done so while the VM still runs. Then the VM's end, proven; only
//! then its loops; and then the loops are asked for once more. A run cut off anywhere in between
//! leaves the disk as a crash of the VM does, and a rerun finds less to do.
//!
//! **Who can have the disk.** An app's: its VM, in which a shared database runs too (a dedicated one has
//! a disk and VM of its own). A mail disk: the mail VM. What a copy that was cut short left, a mount or
//! anybody else is not ours to end: refused.

use super::place::{Done, Placer, Step};
use anyhow::{Context, Result, anyhow, ensure};
use async_trait::async_trait;
use std::path::Path;
use std::time::{Duration, Instant};

/// Who has disks on this machine, and the end of it.
#[async_trait(?Send)]
pub trait Holders {
    /// Whether the VM `vm` runs, whose disk `image` is and is in use. An error if anybody else has it, or
    /// if that can't be told. Changes nothing.
    fn look(&self, vm: &str, image: &Path) -> Result<bool>;
    /// End the VM `vm`, if it runs. `Ok` only once it is proven gone.
    async fn end(&self, vm: &str) -> Result<()>;
    /// Unbind the loops on that very file. `Ok` only once there are none.
    async fn release(&self, image: &Path) -> Result<()>;
}

/// Those of the machine whose data directory it is given. Only the server knows its VMs, so it brings them.
pub type HoldersOf = fn(&Path) -> Box<dyn Holders>;

/// The disk is open in a process that isn't its VM: perhaps only for a moment, as udev looks into one.
#[derive(Debug)]
pub struct OpenElsewhere(pub String);

impl std::fmt::Display for OpenElsewhere {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OpenElsewhere {}

/// How long one that only looks in gets to be done, once the copy is there: hours went into that.
const PASSING: Duration = match cfg!(test) {
    true => Duration::from_millis(500),
    false => Duration::from_secs(5),
};

/// The way that is always there.
const RESTART: &str = "keep the server from starting, restart the machine, then run this again";

impl Placer<'_> {
    /// Refuse what [`free`](Self::free) would refuse too, before hours of fetching.
    pub(super) fn ensure_can_be_freed(&self, vm: &str, image: &Path, replace: bool) -> Result<()> {
        self.look(vm, image, replace).map(|_| ())
    }

    /// `None`: nobody has the disk. Else whether its VM runs.
    fn look(&self, vm: &str, image: &Path, replace: bool) -> Result<Option<bool>> {
        let on = self.loops_on(image)?;
        if on.is_empty() {
            return Ok(None);
        }
        let on = on.join(", ");
        ensure!(
            replace,
            "the disk is in use ({on}), though there is none under its name any more: stopping \
             jkbase-server leaves the VMs running, and one may run on a disk that was deleted. What is on \
             that one is nowhere else, and is lost when the server starts or the machine restarts: if anybody \
             may need it, copy the device to a file first (docs/restore-control.md says how). Then, to go \
             on, {RESTART}"
        );
        let runs = self.holders.look(vm, image).map_err(|e| {
            let said = format!(
                "the disk is in use ({on}), and this can't free it: {e:#}. Nothing was stopped. Once that \
                 is put right, run this again. Or, which stops the VMs of every project, {RESTART}"
            );
            match e.is::<OpenElsewhere>() {
                true => OpenElsewhere(said).into(),
                false => anyhow!(said),
            }
        })?;
        Ok(Some(runs))
    }

    /// See that nobody has the disk, ending its own VM for that. From here on a signal waits.
    /// `replace`: it is there, and the operator said it may go.
    pub(super) async fn free(
        &self,
        vm: &str,
        image: &Path,
        replace: bool,
        halfway: &'static str,
        done: &mut Done,
    ) -> Result<()> {
        let until = Instant::now() + PASSING;
        let used = loop {
            match self.look(vm, image, replace) {
                Err(e) if e.is::<OpenElsewhere>() && Instant::now() < until => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                r => break r?,
            }
        };
        self.interrupt.placing(halfway);
        let Some(runs) = used else {
            return Ok(());
        };
        done.stopped = runs;
        let failed = |what: &str| format!("{what}. Run this again. If it fails again, {RESTART}");
        let ended = self.holders.end(vm).await;
        ended.with_context(|| {
            failed("the disk's VM couldn't be stopped, so its disk wasn't touched")
        })?;
        self.done(Step::Stopped)?;
        let released = self.holders.release(image).await;
        released
            .with_context(|| failed("the disk's VM is stopped, but the disk is still in use"))?;
        let on = self.loops_on(image)?;
        ensure!(
            on.is_empty(),
            failed(&format!(
                "the disk's VM is stopped, but the disk is in use ({})",
                on.join(", ")
            ))
        );
        self.done(Step::Freed)
    }

    fn loops_on(&self, image: &Path) -> Result<Vec<String>> {
        (self.loops)(image).context("looking for loop devices on the disk")
    }
}
