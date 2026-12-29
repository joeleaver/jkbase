//! The two moves of a running VM's data disk, for copying it (docs/disk-backups-design.md): there,
//! from its loop to the live device, and back, on to the copier's loop. Each is one short pause with
//! a hard end (`jkbase_orch::pause`); what must hold about the devices is
//! `jkbase_substrate::disk_copy`'s.
//!
//! At every instant of both, resuming the VM is safe. After any error the app runs on, on a device
//! that has all it was told is written, unless [`On::Lost`] says otherwise.
//!
//! Both block, for up to 10 s and the devices' own waits if Firecracker hangs. So call them on a blocking
//! thread, which owns the [`VmGuard`]: a caller that goes away can't release the lock during a move.

pub(crate) mod held;
mod pace;
pub(crate) mod records;

use crate::adoption::proc_alive_at;
use crate::disk_health::moved::HUNG_MARK;
use crate::vm_lock::VmGuard;
use anyhow::{Context, Result, bail};
use held::Held;
use jkbase_orch::pause::{self, Api, Outcome, Resumed};
use jkbase_orch::vm::DataDrive;
use jkbase_substrate::disk_copy::{CopyDevices, Doubt};
use pace::{Parts, make_ready};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{RwLock, RwLockReadGuard};
use std::time::Duration;
use tracing::info;

/// Where the records say that the VM's disk is: the disk's holder and the handoff record.
pub(crate) trait Records {
    fn name(&self, loop_dev: &Path) -> Result<()>;
}

/// How the VM's Firecracker is told of a device.
pub(crate) trait Drive {
    /// [`DataDrive::seen_as`].
    fn seen_as(&self, dev: &Path) -> Result<PathBuf>;
}

impl Drive for DataDrive {
    fn seen_as(&self, dev: &Path) -> Result<PathBuf> {
        DataDrive::seen_as(self, dev)
    }
}

/// The running VM and how to move it.
pub(crate) struct Vm<'a> {
    pub api: &'a Api,
    pub drive_id: &'a str,
    pub drive: &'a dyn Drive,
    pub records: &'a dyn Records,
    pub held: &'a dyn Held,
    /// Whether a write of this VM failed that its guest hasn't heard of ([`doubt`]).
    pub doubt: Doubt,
    pub budget: Duration,
    /// Whether a move that doesn't fit its pause is refused. An app's is made, and the log says it is slow.
    pub is_jailed: bool,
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
    /// Why it isn't what was asked for. Going there, any error means that there is no copy; if it is a
    /// [`SubstrateError::LoopHeld`](jkbase_substrate::SubstrateError::LoopHeld), another try may do.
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
                (Resumed::Yes, pause::Drive::Old) => On::Old,
                (Resumed::Yes, pause::Drive::New) => On::New,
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
    Doubt::new(Path::new(MARKS).join(MARK), &format!("{pid}-{starttime}"))
}

pub(crate) const MARKS: &str = "/run";
const MARK: &str = "jkbase-disk-write-lost";

/// Remove the marks in `dir` of Firecrackers that are gone, of a lost write as of a hang after a move:
/// they say nothing about any other. That of one that runs stays, whatever left it ([`Doubt`]).
pub(crate) fn forget_the_gone(dir: &Path) -> std::io::Result<()> {
    for f in std::fs::read_dir(dir)? {
        let f = f?;
        let name = f.file_name();
        let of = |n| {
            [MARK, HUNG_MARK]
                .iter()
                .find_map(|m| str::strip_prefix(n, *m))
        };
        let run = name.to_str().and_then(of);
        let run = run.and_then(|r| r.strip_prefix('-')?.split_once('-'));
        let Some((Ok(pid), Ok(starttime))) = run.map(|(p, s)| (p.parse(), s.parse())) else {
            continue;
        };
        if !proc_alive_at(pid, starttime) {
            std::fs::remove_file(f.path())?;
        }
    }
    Ok(())
}

fn is_of(lock: &VmGuard, d: &CopyDevices) -> Result<()> {
    if lock.id() != d.id() {
        bail!("the lock of {} for the disk of {}", lock.id(), d.id());
    }
    Ok(())
}

/// One pause for the move from `old` to `new`, which `work` makes with what it is given.
///
/// A jailed Firecracker's path is made to lead to `new` before the pause, as that may wait for a disk. It
/// leads back if the VM stayed. If nobody knows, it is left: the request may still be carried out.
///
/// The VMM may be the attacker's, and the path names a device by a number that another's disk could get.
/// So at every instant this server holds what the path leads to, and what the VM is on: `new` from before
/// it is named, `old` until the VM has left it, still in the pause, or `new` until the path leads back.
/// Where that can't be told or done, both stay held. What a server that dies in between leaves is put
/// right by the sweep, before it lets go of any device.
fn pause_to_move(
    vm: &Vm<'_>,
    (old, new): (&Path, &Path),
    parts: &Parts,
    work: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
) -> Result<Outcome> {
    let name = |dev| vm.drive.seen_as(dev).context("Firecracker's path");
    vm.held.also(new).context("hold the new device")?;
    // If it fails, `new` stays held: a node half made may be left.
    let seen = name(new)?;
    let mut paused = pause::paused(vm.api, vm.budget, |p| {
        work(&mut || {
            parts.time("drive", || p.move_drive(vm.drive_id, &seen))?;
            let let_go = parts.time("pins", || vm.held.only(new));
            let_go.context("let go of the old device")
        })
    });
    if let Ok(o) = &paused {
        parts.ends(o);
    }
    let stayed = match &paused {
        Ok(o) => o.drive == pause::Drive::Old,
        Err(_) => true,
    };
    let back = || {
        name(old).context("its path still leads to the new device")?;
        vm.held.only(old).context("the new device stays held")
    };
    if stayed && let Err(n) = back() {
        let why = format!("and {n:#}");
        match &mut paused {
            Ok(o) => o.error = o.error.take().map(|e| e.context(why)),
            Err(_) => paused = paused.context(why),
        }
    }
    paused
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
    let parts = Parts::default();
    let named = vm.records.name(d.loop_dev()).context("records");
    let ready = named.and_then(|()| {
        (vm.at)(Step::Recorded);
        make_ready(vm, d.id(), |until| Ok(step.ahead(until)?))
    });
    let mut moved = match ready {
        Err(e) => Moved::not(e),
        Ok(()) => {
            let paused = pause_to_move(vm, (from, d.node()), &parts, |go| {
                (vm.at)(Step::Paused);
                parts.time("push", || step.ready())?;
                (vm.at)(Step::Ready);
                go()?;
                (vm.at)(Step::Moved);
                parts.time("loop", || step.left())?;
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
    parts.log(d.id(), "there", &moved);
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
    if let Err(e) = make_ready(vm, d.id(), |until| Ok(step.ahead(until)?)) {
        return Moved::not(e);
    }
    let parts = Parts::default();
    let paused = pause_to_move(vm, (d.node(), d.loop_dev()), &parts, |go| {
        (vm.at)(Step::Paused);
        parts.time("push", || step.ready())?;
        (vm.at)(Step::Ready);
        go()?;
        (vm.at)(Step::Moved);
        Ok(())
    });
    let moved = match paused {
        Err(e) => Moved::not(e),
        Ok(o) => Moved::after(o),
    };
    parts.log(d.id(), "back", &moved);
    moved
}

/// One pause with no move in it, for a guest that may have missed a notice of its disk's: the resume gives
/// it again. `note` comes last before the pause; if it fails there is none, as if it wouldn't
/// [fit](pace::fits). `pause` is `None` if the VM wasn't touched. Blocks, as the moves do.
pub(crate) fn pause_and_resume(
    lock: &VmGuard,
    api: &Api,
    note: impl FnOnce() -> Result<()>,
) -> Moved {
    let _going = match may_move() {
        Ok(g) => g,
        Err(e) => return Moved::not(e),
    };
    let ready = pace::fits(api, pause::BUDGET, |_| Ok(())).and_then(|()| note());
    let paused = ready.and_then(|()| pause::paused(api, pause::BUDGET, |_| Ok(())));
    let o = match paused {
        Ok(o) => o,
        Err(e) => return Moved::not(e),
    };
    let moved = Moved::after(o);
    let (ms, failed) = (moved.pause.map(|p| p.as_millis()), moved.error.is_some());
    info!(vm = %lock.id(), on = ?moved.on, failed, ms, "paused and resumed a VM");
    moved
}

/// Held for reading by every move, a sleep's too, its push before the pause included, and by the flush
/// before a sleep: a push leaves a mark if it is cut off, and then the app has no copies until it boots
/// anew. One in a disk's own sync can't be stopped, and is cut off if that takes longer than
/// [`LEAVE_WAIT`].
pub(crate) static MOVING: RwLock<()> = RwLock::new(());
/// This server is about to exit. Ends the pushes that are outside a pause.
pub(crate) static LEAVING: AtomicBool = AtomicBool::new(false);
/// For a push to get to its next step, or a pause to its end.
pub(crate) const LEAVE_WAIT: Duration = Duration::from_secs(3);

/// A planned restart waits for a move in progress, and lets none begin.
pub(crate) fn may_move() -> Result<RwLockReadGuard<'static, ()>> {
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

#[cfg(test)]
pub(crate) mod onbox;

#[cfg(test)]
#[path = "disk_moves_tests.rs"]
mod pauses;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_marks_of_firecrackers_that_are_gone_go() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let began = crate::adoption::proc_starttime(me).unwrap();
        let mark = |rest: &str| dir.path().join(format!("{MARK}{rest}"));
        let stay = [
            mark(&format!("-{me}-{began}")),
            mark("-of-another-kind"),
            dir.path().join("1-1"),
        ];
        // Its pid is another's now.
        let gone = mark(&format!("-{me}-{}", began + 1));
        let hung = |began| dir.path().join(format!("{HUNG_MARK}-{me}-{began}"));
        let (hangs, hung) = (hung(began), hung(began + 1));
        for f in stay.iter().chain([&gone, &hangs, &hung]) {
            std::fs::write(f, "").unwrap();
        }
        forget_the_gone(dir.path()).unwrap();
        assert!(!gone.exists() && !hung.exists() && hangs.exists());
        assert!(stay.iter().all(|f| f.exists()));
    }
}
