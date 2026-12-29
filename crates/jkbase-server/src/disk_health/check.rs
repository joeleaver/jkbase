//! One check of one VM: ask, look, ask again, until the looks add up to a verdict.

use super::judge::{
    Answer, Look, OWN_WRITES, OwnDisk, Signals, Verdict, Why, had_cpu, is_quiet, judge,
};
use jkbase_substrate::device_io::DeviceIo;
use std::time::Duration;
use tokio::time::Instant;

/// A question open for this long puts the VM in doubt: only then is anything looked at beside the answer.
pub(super) const DOUBT: Duration = Duration::from_secs(2);
/// Between two asks, the first ones sooner.
const ASK_AGAIN: Duration = Duration::from_secs(2);
const SOON: Duration = Duration::from_millis(100);
/// Between two looks at the host's signals.
const LOOK_AGAIN: Duration = Duration::from_secs(5);

/// Why there is no VM to ask.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NotNow {
    Changes,
    /// This one runs, but nobody is to ask it: cut off from the network, or without an address.
    CutOff(u64),
    /// What says where it is can't be read in time.
    Hangs,
}

/// What a check sees. Nothing in here changes a VM, takes its lock or counts as its use.
pub(super) trait World {
    /// A VM that runs, as of one moment.
    type Vm;
    async fn vm(&self, id: &str) -> Result<Self::Vm, NotNow>;
    fn incarnation(&self, vm: &Self::Vm) -> u64;
    /// Which VM `id` is now, whoever is at work on it. `None` if there is none.
    async fn current(&self, id: &str) -> Option<u64>;
    /// Whether it still is that VM, running and in nobody's hands.
    async fn is_same(&self, vm: &Self::Vm) -> bool;
    /// [`is_same`](Self::is_same), and it can still be asked where it was: not cut off, nor switched off.
    /// `None` if only that can't be read in time.
    async fn is_unchanged(&self, vm: &Self::Vm) -> Option<bool>;
    async fn ask(&self, vm: &Self::Vm, number: u64) -> Answer;
    async fn device(&self, vm: &Self::Vm) -> Option<DeviceIo>;
    async fn signals(&self, vm: &Self::Vm) -> Option<Signals>;
    fn own_disk(&self, since: Instant) -> OwnDisk;
    /// Random, so that no guest has the answer ready and none is used twice. `None` if there is no chance.
    fn number(&self) -> Option<u64>;
}

/// What earlier checks of the same VM left for this one.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Before {
    /// Its device after it was last well, or found busy. Leave it alone if that completed writes since.
    pub unless_busy: Option<DeviceIo>,
    /// The last signals, if it is in doubt: what moved between two checks counts too.
    pub signals: Option<Signals>,
}

#[derive(Debug, Clone)]
pub(super) struct Outcome {
    pub verdict: Verdict,
    /// From the question to the verdict.
    pub took: Duration,
    /// Its device, if it is well or busy.
    pub device: Option<DeviceIo>,
    pub looks: Vec<Look>,
    /// Nothing moved, and nothing was wrong with the host, at any look since the check before.
    pub is_quiet: bool,
}

impl Outcome {
    pub(super) fn of(verdict: Verdict) -> Self {
        Self {
            verdict,
            took: Duration::ZERO,
            device: None,
            looks: vec![],
            is_quiet: false,
        }
    }

    /// The oldest first.
    pub(super) fn signals(&self) -> impl DoubleEndedIterator<Item = &Signals> {
        self.looks.iter().filter_map(|l| l.signals.as_ref())
    }

    pub(super) fn last_signals(&self) -> Option<&Signals> {
        self.signals().next_back()
    }

    /// Whether the guest hangs, for whoever does something about it.
    pub(super) fn hangs(&self) -> bool {
        match self.verdict {
            Verdict::Guest => true,
            Verdict::Silent => had_cpu(&self.signals().collect::<Vec<_>>()),
            _ => false,
        }
    }
}

const CHANGES: Verdict = Verdict::CantTell(Why::Changes);

pub(super) async fn check<W: World>(world: &W, id: &str, before: &Before) -> Outcome {
    let vm = match world.vm(id).await {
        Ok(vm) => vm,
        Err(NotNow::Changes | NotNow::CutOff(_)) => return Outcome::of(CHANGES),
        Err(NotNow::Hangs) => return is_it_the_host(world).await,
    };
    if let Some(then) = &before.unless_busy
        && let Some(now) = world.device(&vm).await
        && wrote_since(then, &now)
    {
        return Outcome {
            device: Some(now),
            ..Outcome::of(Verdict::Busy)
        };
    }
    let Some(number) = world.number() else {
        return Outcome::of(Verdict::CantTell(Why::Unclear));
    };
    let begun = Instant::now();
    let mut looks: Vec<Look> = vec![];
    let mut looked: Option<Instant> = None;
    loop {
        let answer = world.ask(&vm, number).await;
        let is_open = matches!(answer, Answer::Open | Answer::Silent);
        let in_doubt = is_open && begun.elapsed() >= DOUBT;
        let mut signals = None;
        // Whatever was heard and seen is of this VM only if it was there all the while. A cut-off lasts
        // for longer than it is between two of these looks, and may be over by the verdict. What can't
        // be read is no change: the host's disk may hang.
        let is_same;
        if in_doubt && looked.is_none_or(|l| l.elapsed() >= LOOK_AGAIN) {
            looked = Some(Instant::now());
            signals = world.signals(&vm).await;
            is_same = world.is_unchanged(&vm).await != Some(false);
        } else {
            is_same = world.is_same(&vm).await;
        }
        if !is_same {
            return Outcome::of(CHANGES);
        }
        looks.push(Look {
            at: Instant::now(),
            answer,
            signals,
        });
        let own = match in_doubt {
            true => world.own_disk(begun),
            false => OwnDisk::NotAsked,
        };
        let took = begun.elapsed();
        if let Some(verdict) = judge(&looks, &own, took) {
            return concluded(world, &vm, before, looks, verdict, took).await;
        }
        let pause = SOON * 2u32.pow(looks.len().min(6) as u32);
        tokio::time::sleep(pause.min(ASK_AGAIN)).await;
    }
}

async fn concluded<W: World>(
    world: &W,
    vm: &W::Vm,
    before: &Before,
    looks: Vec<Look>,
    verdict: Verdict,
    took: Duration,
) -> Outcome {
    let device = match verdict {
        Verdict::Well => world.device(vm).await,
        // It may be read from the disk that hangs, and says nothing about that.
        Verdict::Host { own: true } => None,
        _ if world.is_unchanged(vm).await != Some(true) => return Outcome::of(CHANGES),
        _ => None,
    };
    let seen = looks.iter().filter_map(|l| l.signals.as_ref());
    let all: Vec<&Signals> = before.signals.iter().chain(seen).collect();
    let is_quiet = is_quiet(&all);
    Outcome {
        verdict,
        took,
        device,
        looks,
        is_quiet,
    }
}

/// Nobody can say where the VM is. That is the host's trouble or nobody's.
async fn is_it_the_host(world: &impl World) -> Outcome {
    let begun = Instant::now();
    loop {
        match world.own_disk(begun) {
            OwnDisk::Waits(w) if w >= super::judge::HANG => {
                return Outcome::of(Verdict::Host { own: true });
            }
            OwnDisk::Waits(_) if begun.elapsed() < super::judge::LONGEST => {}
            _ => return Outcome::of(Verdict::CantTell(Why::Unclear)),
        }
        tokio::time::sleep(ASK_AGAIN).await;
    }
}

/// Whether the guest wrote since `then`: more than the agent's own block of the last check costs.
fn wrote_since(then: &DeviceIo, now: &DeviceIo) -> bool {
    then.number == now.number && now.writes.saturating_sub(then.writes) > OWN_WRITES
}

#[cfg(test)]
#[path = "check_tests.rs"]
pub(super) mod tests;
