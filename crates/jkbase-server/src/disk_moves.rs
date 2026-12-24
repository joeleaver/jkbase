//! The two moves of a running VM's data disk, for copying it (docs/disk-backups-design.md): there,
//! from its loop to the live device, and back, on to the copier's loop. Each is one short pause with
//! a hard end (`jkbase_orch::pause`); what must hold about the devices is
//! `jkbase_substrate::disk_copy`'s.
//!
//! At every instant of both, resuming the VM is safe. After any error the app runs on, on a device
//! that has all it was told is written, unless [`On::Lost`] says otherwise.
//!
//! Both block, for up to 10 s and the devices' own waits if Firecracker hangs: call them on a blocking thread, which owns the
//! [`VmGuard`], so that a caller that goes away can't release the lock during a move.

pub(crate) mod records;

use crate::vm_lock::VmGuard;
use anyhow::{Context, Result, bail};
use jkbase_orch::pause::{self, Drive, Outcome, Resumed};
use jkbase_orch::vm::FcProcess;
use jkbase_substrate::disk_copy::{Copies, CopyDevices, Doubt, has_open};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

/// Where the records say that the VM's disk is: the disk's holder and the handoff record.
pub(crate) trait Records {
    fn name(&self, loop_dev: &Path) -> Result<()>;
}

/// The running VM and how to move it.
pub(crate) struct Vm<'a> {
    /// Firecracker's API socket.
    pub api: &'a Path,
    pub drive_id: &'a str,
    pub records: &'a dyn Records,
    /// Whether a write of this VM failed that its guest hasn't heard of ([`doubt`]).
    pub doubt: Doubt,
    pub budget: Duration,
    /// Called at each step, for tests that stall or kill there.
    pub at: &'a dyn Fn(Step),
}

/// The points between which a move is at all times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The records name loop B; the app runs.
    Recorded,
    Paused,
    /// Pushed down and checked, still on the old device.
    Ready,
    Moved,
    /// Loop A is gone and nobody else can write; not committed yet.
    Alone,
}

/// Where the VM is after a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum On {
    Old,
    New,
    /// Firecracker didn't say where the disk is, or that the VM runs. The caller stops it and boots
    /// it anew, which waits for its loops as any boot does: nothing written is lost.
    Lost,
}

#[derive(Debug)]
pub(crate) struct Moved {
    pub on: On,
    /// `None` if the VM wasn't paused.
    pub pause: Option<Duration>,
    /// Why it isn't what was asked for. Going there, any error means that there is no copy.
    pub error: Option<anyhow::Error>,
}

impl Moved {
    fn not(error: anyhow::Error) -> Self {
        Self {
            on: On::Old,
            pause: None,
            error: Some(error),
        }
    }

    fn after(o: Outcome) -> Self {
        Self {
            on: match (o.resumed, o.drive) {
                (Resumed::Yes, Drive::Old) => On::Old,
                (Resumed::Yes, Drive::New) => On::New,
                _ => On::Lost,
            },
            pause: Some(o.length),
            error: o.error,
        }
    }
}

/// The mark of the Firecracker `pid`, started at `starttime`. On a tmpfs, and not in a directory that
/// systemd empties when the server stops: it is for the next server.
pub(crate) fn doubt(pid: u32, starttime: u64) -> Doubt {
    Doubt::new("/run/jkbase-disk-write-lost", &format!("{pid}-{starttime}"))
}

fn is_of(lock: &VmGuard, d: &CopyDevices) -> Result<()> {
    if lock.id() != d.id() {
        bail!("the lock of {} for the disk of {}", lock.id(), d.id());
    }
    Ok(())
}

/// Move the VM from `from`, its loop, to the live device. If there is no error, the frozen device
/// shows the disk as it was in the pause, and may be read without the lock.
pub(crate) fn there(lock: &VmGuard, d: &CopyDevices, from: &Path, vm: &Vm<'_>) -> Moved {
    let _going = match may_move() {
        Ok(g) => g,
        Err(e) => return Moved::not(e),
    };
    let doubt = vm.doubt.clone().stopped_by(&LEAVING);
    let mut step = match is_of(lock, d).and_then(|()| Ok(d.there(from, &doubt)?)) {
        Ok(s) => s,
        Err(e) => return Moved::not(e),
    };
    // Before the move: a server that starts after a crash finds the VM on this loop or on the live
    // device over it, or it is still on the old one, which it then sees.
    let named = vm.records.name(d.loop_dev()).context("records");
    let mut moved = match named {
        Err(e) => Moved::not(e),
        Ok(()) => {
            (vm.at)(Step::Recorded);
            let paused = pause::paused(vm.api, vm.budget, |p| {
                (vm.at)(Step::Paused);
                step.ready()?;
                (vm.at)(Step::Ready);
                p.move_drive(vm.drive_id, d.node())?;
                (vm.at)(Step::Moved);
                step.left()?;
                (vm.at)(Step::Alone);
                Ok(())
            });
            match paused {
                Err(e) => Moved::not(e),
                Ok(o) => {
                    if o.committed {
                        d.committed();
                    }
                    Moved::after(o)
                }
            }
        }
    };
    if let Some(e) = &moved.error {
        d.void(format!("the move there: {e:#}"));
        if moved.on == On::Old
            && let Err(r) = vm.records.name(from)
        {
            moved.error = moved
                .error
                .map(|e| e.context(format!("and the records still name the new loop: {r:#}")));
        }
    }
    moved
}

/// Move the VM from the live device on to loop B, which its records name already. Tried again later
/// if it fails: meanwhile the app runs on where it is. The frozen view must have been dropped.
pub(crate) fn back(lock: &VmGuard, d: &CopyDevices, vm: &Vm<'_>) -> Moved {
    let _going = match may_move() {
        Ok(g) => g,
        Err(e) => return Moved::not(e),
    };
    let doubt = vm.doubt.clone().stopped_by(&LEAVING);
    let step = match is_of(lock, d).and_then(|()| Ok(d.back(&doubt)?)) {
        Ok(s) => s,
        Err(e) => return Moved::not(e),
    };
    let paused = pause::paused(vm.api, vm.budget, |p| {
        (vm.at)(Step::Paused);
        step.ready()?;
        (vm.at)(Step::Ready);
        p.move_drive(vm.drive_id, d.loop_dev())?;
        (vm.at)(Step::Moved);
        Ok(())
    });
    match paused {
        Err(e) => Moved::not(e),
        Ok(o) => Moved::after(o),
    }
}

/// Held for reading by every move, its push before the pause included: that one leaves a mark if it is
/// cut off, and then the app has no copies until it boots anew.
static MOVING: RwLock<()> = RwLock::new(());
/// This server is about to exit. Ends the pushes that are outside a pause.
static LEAVING: AtomicBool = AtomicBool::new(false);
/// For a push to get to its next step, or a pause to its end.
const LEAVE_WAIT: Duration = Duration::from_secs(3);

/// A planned restart waits for a move in progress, and lets none begin.
fn may_move() -> Result<RwLockReadGuard<'static, ()>> {
    let going = MOVING.read().unwrap_or_else(|e| e.into_inner());
    if LEAVING.load(Ordering::SeqCst) {
        bail!("the server is going down");
    }
    Ok(going)
}

/// Called when the server is about to exit and leave its VMs running. A pause that hangs is left to the
/// next server, which resumes the VM.
pub(crate) async fn no_more_pauses() {
    LEAVING.store(true, Ordering::SeqCst);
    let last = tokio::task::spawn_blocking(|| {
        drop(MOVING.write().unwrap_or_else(|e| e.into_inner()));
    });
    let _ = tokio::time::timeout(LEAVE_WAIT, last).await;
}

/// A VM going to sleep, whose disk may be in a copy.
pub(crate) struct Sleeper {
    copies: Copies,
    id: String,
    fc: FcProcess,
    doubt: Doubt,
}

impl Sleeper {
    pub(crate) fn new(copies: &Copies, id: &str, fc: FcProcess) -> Self {
        Self {
            copies: copies.clone(),
            id: id.to_string(),
            fc,
            doubt: doubt(fc.pid, fc.starttime),
        }
    }

    /// In the hibernation's pause: if the VM is on a copy's live device, push that down and name loop B
    /// for it to go to. A memory snapshot thus always names a loop, and the copy reads on. An error
    /// means: no memory snapshot.
    pub(crate) async fn leave_live(&self) -> Result<Option<PathBuf>> {
        let Some(d) = self.copies.devices(&self.id) else {
            return Ok(None);
        };
        let (copies, id, pid) = (self.copies.clone(), self.id.clone(), self.fc.pid);
        let doubt = self.doubt.clone();
        tokio::task::spawn_blocking(move || {
            if !has_open(pid, d.node())? {
                return Ok(None);
            }
            let begun = Instant::now();
            d.asleep(&doubt)?.ready()?;
            copies.on_loop(&id, true);
            // The VM is paused: this adds to how long its sleep takes.
            let ms = begun.elapsed().as_millis();
            tracing::info!(project = %id, ms, "going to sleep off a copy's live device");
            Ok(Some(d.loop_dev().to_path_buf()))
        })
        .await?
    }
}

#[cfg(test)]
pub(crate) mod onbox;
