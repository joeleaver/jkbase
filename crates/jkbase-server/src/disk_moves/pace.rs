//! A move's time: whether it fits its pause now, asked before it, and where it went.

use super::quiet::Holding;
use super::{Moved, On, Vm};
use anyhow::{Context, Result, bail};
use jkbase_orch::pause::{self, Api, Outcome};
use std::cell::RefCell;
use std::fmt;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// How often the pages that came meanwhile are written down again before a move is given up.
const TRIES: u32 = 3;

/// Before a jailed VM is paused, hold its I/O, and see that the pause [`fits`]. An app's is moved whatever
/// this finds, as it always was: its copy may do on a disk that is slow just now, and doesn't fail for this.
pub(super) fn make_ready<'a>(
    vm: &'a Vm<'_>,
    id: &str,
    push: impl FnMut(Instant) -> Result<()>,
) -> Result<Option<Holding<'a>>> {
    let begun = Instant::now();
    let answered = pause::answers(vm.api, vm.budget);
    let Some(quiet) = &vm.quiet else {
        let (ms, slow) = (begun.elapsed().as_millis(), begun.elapsed() > vm.budget / 2);
        if slow || answered.is_err() {
            warn!(project = %id, ms, "Firecracker is slow to answer, so the pause for a disk copy may be long");
        }
        return Ok(None);
    };
    answered.context("ahead of the pause")?;
    let holding = quiet.hold(vm.api)?;
    fits(vm.api, vm.budget, push)?;
    Ok(Some(holding))
}

/// Before anything is paused, do what the pause will wait for, and see that it is quick. `push` writes
/// the app's pages down until the time it is given. Firecracker does its guest's I/O on the thread that
/// answers requests: behind a read from a slow disk it would do neither the move nor the resume, and
/// nobody could cut that short.
///
/// An error means "not now": the VM runs on where it is, unpaused.
pub(super) fn fits(
    api: &Api,
    budget: Duration,
    mut push: impl FnMut(Instant) -> Result<()>,
) -> Result<()> {
    let mut took = Duration::ZERO;
    for _ in 0..TRIES {
        let begun = Instant::now();
        push(begun + budget).context("ahead of the pause")?;
        pause::answers(api, budget).context("ahead of the pause")?;
        took = begun.elapsed();
        if took <= budget / 2 {
            return Ok(());
        }
    }
    bail!("the disk is too slow for a pause of {budget:?} now: {took:?} for a part of it")
}

/// How long each part of one pause took, in order.
#[derive(Default)]
pub(super) struct Parts(RefCell<Vec<(&'static str, Duration)>>);

impl Parts {
    /// Noted also if it fails: that may be why.
    pub fn time<T>(&self, part: &'static str, work: impl FnOnce() -> T) -> T {
        let begun = Instant::now();
        let done = work();
        self.0.borrow_mut().push((part, begun.elapsed()));
        done
    }

    /// Firecracker's own, at both ends.
    pub fn ends(&self, o: &Outcome) {
        let mut parts = self.0.borrow_mut();
        parts.insert(0, ("pause", o.pausing));
        parts.push(("resume", o.resuming));
    }

    /// One line for each pause, whatever came of it.
    pub fn log(&self, id: &str, way: &str, m: &Moved) {
        let Some(length) = m.pause else {
            return;
        };
        let on = match m.on {
            On::Old => "old",
            On::New => "new",
            On::Lost => "unknown",
        };
        let (ms, failed) = (length.as_millis(), m.error.is_some());
        info!(vm = %id, way, on, failed, ms, parts = %self, "paused a VM to move its disk");
    }
}

/// In ms: `pause 0.3, push 1.2, drive 0.8, …`
impl fmt::Display for Parts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (part, took)) in self.0.borrow().iter().enumerate() {
            let sep = if i == 0 { "" } else { ", " };
            write!(f, "{sep}{part} {:.1}", took.as_secs_f64() * 1e3)?;
        }
        Ok(())
    }
}
