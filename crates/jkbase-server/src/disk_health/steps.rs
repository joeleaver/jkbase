//! What is done for a VM whose guest hangs on its disk (docs/hung-guest-design.md, "Getting out"): a pause
//! and resume, then, if the disk is on a copy's device, the way back from it. Both are what a copy does
//! to a VM anyway. **Nothing in here can stop or start one.**
//!
//! Right before each step the guest is asked anew and the host looked at once more, and the step looks
//! again under the VM's lock whether it is that VM still. Whatever doesn't fit ends it, and no step is made.

use super::check::{Before, DOUBT, Outcome, World, check};
use super::judge::{Answer, OwnDisk, Signals, Verdict, fit_a_hang};
use std::time::Duration;
use tokio::time::{Instant, sleep};
use tracing::{debug, error, info, warn};

/// Between a step and the question whether it helped.
pub(super) const TAKES_EFFECT: Duration = Duration::from_secs(30);
/// For the look before a step.
const LOOK_WAIT: Duration = Duration::from_secs(10);
/// Why no step follows.
pub(super) const TURNED_OFF: &str = "the check was turned off";
const ASK_AGAIN: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    PauseAndResume,
    /// The copy ends, and the disk is on its loop again.
    OffTheCopy,
}

impl Step {
    pub(super) fn word(self) -> &'static str {
        match self {
            Self::PauseAndResume => "pause and resume",
            Self::OffTheCopy => "back from the copy's device",
        }
    }
}

/// How a step went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Did {
    /// The VM wasn't touched.
    Not(String),
    /// Nor was it now, nor will it be while things are as they are: the step can't be noted.
    Never(String),
    /// It was, and this went wrong with it.
    Made(Option<String>),
}

type Vm<H> = <<H as Hands>::World as World>::Vm;

/// The only two things that a verdict can lead to. Each takes the VM's lock if it is free, waits for
/// nobody's, and does nothing to a VM that isn't `vm` any more or that somebody is at work on.
pub(super) trait Hands {
    type World: World;
    fn world(&self) -> &Self::World;
    /// Also counts, and does nothing if the VM had all it gets.
    async fn pause_and_resume(&self, vm: &Vm<Self>) -> Did;
    async fn off_the_copy(&self, vm: &Vm<Self>) -> Did;
    /// The VM hung before its disk was moved, and the copy was begun all the same: it may be the last
    /// there is.
    fn is_copied_hung(&self, vm: &Vm<Self>) -> bool;
    /// The operator turned the check off.
    fn is_off(&self) -> bool;
    /// A line for the hang's report.
    async fn report(&self, line: String);
}

/// What came of it.
#[derive(Debug, Default)]
pub(super) struct Went {
    pub steps: Vec<Step>,
    pub healed_by: Option<Step>,
    /// What the last check after a step found.
    pub last: Option<Outcome>,
    /// Why no step can be taken, now or later.
    pub never: Option<&'static str>,
}

/// `found`: the verdict that leads here. For whoever has the VM's turn, so that nobody else asks.
pub(super) async fn run<H: Hands>(h: &H, id: &str, incarnation: u64, found: &Outcome) -> Went {
    let mut went = Went::default();
    if found.verdict != Verdict::Guest {
        return went;
    }
    let world = h.world();
    // Of the whole check: the few seconds since say nothing of the VM's CPU.
    let mut seen: Vec<Signals> = found.signals().cloned().collect();
    for step in [Step::PauseAndResume, Step::OffTheCopy] {
        let vm = match world.vm(id).await {
            Ok(vm) if world.incarnation(&vm) == incarnation => vm,
            _ => return ended(went, h, id, "the VM is changing").await,
        };
        let on_copy = match still_hangs(world, &vm, &seen).await {
            Ok(on_copy) => on_copy,
            Err(why) => return ended(went, h, id, why).await,
        };
        if step == Step::OffTheCopy && !on_copy {
            break;
        }
        if step == Step::OffTheCopy && h.is_copied_hung(&vm) {
            h.report("its copy goes on: it was begun although the VM hung".into())
                .await;
            break;
        }
        // It may have been since the hang was found, or since the step before.
        if h.is_off() {
            return ended(went, h, id, TURNED_OFF).await;
        }
        let did = match step {
            Step::PauseAndResume => h.pause_and_resume(&vm).await,
            Step::OffTheCopy => h.off_the_copy(&vm).await,
        };
        let wrong = match did {
            Did::Not(why) => return ended(went, h, id, &why).await,
            Did::Never(why) => {
                went.never = Some("a step can't be noted");
                return ended(went, h, id, &why).await;
            }
            Did::Made(wrong) => wrong,
        };
        went.steps.push(step);
        let but = wrong.as_deref().unwrap_or("nothing");
        warn!(vm = %id, step = step.word(), went_wrong = but, "disk check: a step was taken for a VM whose disk doesn't answer");
        // The report may be of the silence before.
        let line = format!(
            "step, as the guest hangs: {}; went wrong: {but}",
            step.word()
        );
        h.report(line).await;

        sleep(TAKES_EFFECT).await;
        let before = Before {
            unless_busy: None,
            signals: seen.pop(),
        };
        let o = check(world, id, &before).await;
        // What another VM by that name says is no success.
        if world.current(id).await != Some(incarnation) {
            return ended(went, h, id, "the VM is gone").await;
        }
        let verdict = o.verdict.clone();
        seen = o.signals().cloned().collect();
        went.last = Some(o);
        h.report(format!("{TAKES_EFFECT:?} later: {verdict:?}"))
            .await;
        match verdict {
            Verdict::Well | Verdict::Failed(_) => {
                went.healed_by = Some(step);
                info!(vm = %id, healed_by = step.word(), "disk check: the VM's disk answers again after a step");
                return went;
            }
            Verdict::Guest => {}
            // Something else by now, and none of it leads to a step.
            _ => return ended(went, h, id, "it isn't told that the guest hangs").await,
        }
    }
    error!(vm = %id, steps = went.steps.len(), "disk check: the VM's disk still doesn't answer after its steps");
    h.report("no step helped".into()).await;
    went
}

/// Before its first step it is the next check's to say what the VM's state is.
async fn ended<H: Hands>(went: Went, h: &H, id: &str, why: &str) -> Went {
    if went.steps.is_empty() {
        debug!(vm = %id, why, "disk check: no step now");
    } else {
        warn!(vm = %id, why, "disk check: whether a step helped isn't told, and no other is taken");
        h.report(format!("no further step: {why}")).await;
    }
    went
}

/// One more look, before a step or a restart: the guest answers but not for its disk, and from the first of `seen`, the check's that led
/// here, until now nothing moved, the VM had CPU to spare and nothing was wrong with the host. Whether the
/// disk is on a copy's device.
pub(super) async fn still_hangs<W: World>(
    world: &W,
    vm: &W::Vm,
    seen: &[Signals],
) -> Result<bool, &'static str> {
    let number = world.number().ok_or("no number to ask with")?;
    let begun = Instant::now();
    // Our number was open then. Once is no hang: any write is, just begun.
    let mut opened: Option<Instant> = None;
    loop {
        match world.ask(vm, number).await {
            Answer::Open if opened.is_some_and(|at| at.elapsed() >= DOUBT) => break,
            Answer::Open => _ = opened.get_or_insert_with(Instant::now),
            Answer::Silent if begun.elapsed() < LOOK_WAIT => {}
            Answer::Silent => return Err("the agent doesn't answer"),
            _ => return Err("the disk isn't said to hang any more"),
        }
        sleep(ASK_AGAIN).await;
    }
    loop {
        match world.own_disk(begun) {
            OwnDisk::Answers => break,
            OwnDisk::Waits(_) | OwnDisk::NotAsked if begun.elapsed() < LOOK_WAIT => {}
            _ => return Err("the host's own disk doesn't answer"),
        }
        sleep(ASK_AGAIN).await;
    }
    let now = world.signals(vm).await.ok_or("the host can't tell")?;
    let all: Vec<&Signals> = seen.iter().chain([&now]).collect();
    if !fit_a_hang(&all) {
        return Err("something moves, the VM may be short of CPU, or the host is at fault");
    }
    if world.is_unchanged(vm).await != Some(true) {
        return Err("the VM is changing");
    }
    Ok(now.device.is_some_and(|d| d.on_copy))
}

#[cfg(test)]
#[path = "steps_tests.rs"]
mod tests;
