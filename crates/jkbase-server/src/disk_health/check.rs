//! One check of one VM: ask, look, ask again, until the looks add up to a verdict.

use super::judge::{Answer, Look, OWN_WRITES, OwnDisk, Signals, Verdict, Why, is_quiet, judge};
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

/// How long somebody may be at work on a VM in doubt, all in all, without the question starting over. A
/// mail VM's fence is looked at every 30 s, for a moment, and a hang takes as long to tell.
const IN_HANDS: Duration = Duration::from_secs(5);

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
    /// [`is_same`](Self::is_same), and what the store says of it is as it was.
    async fn is_unchanged(&self, vm: &Self::Vm) -> bool;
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

    pub(super) fn last_signals(&self) -> Option<&Signals> {
        self.looks.iter().rev().find_map(|l| l.signals.as_ref())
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
    let mut begun = Instant::now();
    let mut in_hands = Duration::ZERO;
    let mut looks: Vec<Look> = vec![];
    let mut looked: Option<Instant> = None;
    loop {
        let answer = world.ask(&vm, number).await;
        let is_open = matches!(answer, Answer::Open | Answer::Silent);
        let in_doubt = is_open && begun.elapsed() >= DOUBT;
        let mut signals = None;
        if in_doubt && looked.is_none_or(|l| l.elapsed() >= LOOK_AGAIN) {
            looked = Some(Instant::now());
            signals = world.signals(&vm).await;
        }
        // Whatever was heard and seen is of this VM only if it was there all the while.
        if !world.is_same(&vm).await {
            let since = Instant::now();
            if !is_left_alone(world, id, &vm, &looks, IN_HANDS.saturating_sub(in_hands)).await {
                return Outcome::of(CHANGES);
            }
            // The answer may be of meanwhile: it is asked again. Nor is that time the guest's.
            let taken = since.elapsed();
            in_hands += taken;
            begun += taken;
            looked = None;
            continue;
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
            return concluded(world, (id, &vm), before, looks, verdict, took).await;
        }
        let pause = SOON * 2u32.pow(looks.len().min(6) as u32);
        tokio::time::sleep(pause.min(ASK_AGAIN)).await;
    }
}

/// Whether whoever is at work on a VM that was in doubt already is done `within` that time, and left it
/// the same: the VM, and the device its disk is on.
async fn is_left_alone<W: World>(
    world: &W,
    id: &str,
    vm: &W::Vm,
    looks: &[Look],
    within: Duration,
) -> bool {
    let Some(then) = looks.iter().rev().find_map(|l| l.signals.as_ref()) else {
        return false;
    };
    let again = async {
        while world.current(id).await == Some(world.incarnation(vm)) {
            if world.is_same(vm).await {
                return true;
            }
            tokio::time::sleep(SOON).await;
        }
        false
    };
    if !tokio::time::timeout(within, again).await.unwrap_or(false) {
        return false;
    }
    let number = |d: Option<DeviceIo>| d.map(|d| d.number);
    number(world.device(vm).await) == number(then.device.clone())
}

async fn concluded<W: World>(
    world: &W,
    (id, vm): (&str, &W::Vm),
    before: &Before,
    looks: Vec<Look>,
    verdict: Verdict,
    took: Duration,
) -> Outcome {
    let device = match verdict {
        Verdict::Well => world.device(vm).await,
        // It may be read from the disk that hangs, and says nothing about that.
        Verdict::Host { own: true } => None,
        _ => {
            let is_unchanged = world.is_unchanged(vm).await
                || is_left_alone(world, id, vm, &looks, IN_HANDS).await
                    && world.is_unchanged(vm).await;
            if !is_unchanged {
                return Outcome::of(CHANGES);
            }
            None
        }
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
