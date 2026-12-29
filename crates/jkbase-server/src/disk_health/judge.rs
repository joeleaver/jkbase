//! What the looks at one VM add up to: pure, and one for all roles. Doubt goes to the milder verdict.

use jkbase_substrate::device_io::DeviceIo;
use std::time::Duration;
use tokio::time::Instant;

/// A question that isn't done for this long may be a hang. Single commits stall for up to 14 s on a slow
/// disk.
pub(super) const HANG: Duration = Duration::from_secs(30);
/// When a check ends that comes to no verdict.
pub(super) const LONGEST: Duration = Duration::from_secs(60);
/// What the looks at the host's signals must span before nothing seen in them means anything. The kernel
/// counts a wait for a CPU up to 2 s late, and a host short of CPU reads it up to 5 s after `Signals::at`:
/// a VM that waits all the time still shows 13 s of 20, more than [`SHORT_OF_CPU`]. A check's looks span
/// about 25 s at its 30th second; if some came late or not at all, it goes on before it says "guest".
/// "Silent" it says all the same: whoever acts on that asks [`had_cpu`], which wants this span.
const SEEN_FOR: Duration = Duration::from_secs(20);
/// A VM that wants more of one CPU than this, what it had and what it waited for together, may be too
/// short of it to get to its own write: something in it works or spins, or the host is overloaded. Of one
/// CPU, however many it has: one thread is enough to keep the file system's journal, and has one at most.
/// Not less: an idle VM on a host at work had up to 2.4%, and an app that serves has far more.
const SHORT_OF_CPU: f64 = 0.5;
/// The strict rule wants a VM that does next to nothing too: an engine at work has more than this.
const AT_WORK: f64 = 0.1;
/// What the agent's own block costs the device at most: the block, the filesystem's journal and what it
/// notes where. They come up to half a minute after the question, when the host writes its cache, and
/// would have a guest that hangs look busy.
pub(super) const OWN_WRITES: u64 = 8;

/// What the agent said to one question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Answer {
    /// Nothing in time.
    Silent,
    /// It doesn't speak of a disk: an agent from before the question, or one without a disk.
    NoDisk,
    /// Not what an agent says.
    Odd,
    /// Our number isn't done.
    Open,
    Done,
    /// The disk came back with this error.
    Failed(String),
    /// This error came before the disk was asked.
    Untried(String),
}

/// Of a VM so far, in µs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CpuTime {
    pub used: u64,
    /// A thread of it was ready to run and got no CPU.
    pub waited: u64,
}

/// The host's own signals for one VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Signals {
    pub at: Instant,
    pub device: Option<DeviceIo>,
    pub cpu: Option<CpuTime>,
    pub firecracker_answers: bool,
    /// A thread of Firecracker's was in the kernel's uninterruptible wait.
    pub waits_for_disk: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Look {
    pub at: Instant,
    pub answer: Answer,
    /// Not at each look.
    pub signals: Option<Signals>,
}

/// The host's own write to its own disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OwnDisk {
    NotAsked,
    Waits(Duration),
    Answers,
    Fails,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    Well,
    /// It doesn't hang either: it came back with this error.
    Failed(String),
    /// Not asked: its device completed writes since the last look.
    Busy,
    Slow,
    /// `own`: the host's own write hangs too.
    Host {
        own: bool,
    },
    Guest,
    Silent,
    CantTell(Why),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Why {
    /// It is being started, stopped, slept, moved, … or is another VM by now.
    Changes,
    NoDisk,
    Odd,
    Untried(String),
    /// The signals are missing, or don't fit together.
    Unclear,
}

/// `None`: go on looking. `asked`: how long ago the question was.
pub(super) fn judge(looks: &[Look], own: &OwnDisk, asked: Duration) -> Option<Verdict> {
    let last = looks.last()?;
    match &last.answer {
        Answer::Done => return Some(Verdict::Well),
        Answer::Failed(error) => return Some(Verdict::Failed(error.clone())),
        Answer::Untried(error) => return Some(Verdict::CantTell(Why::Untried(error.clone()))),
        Answer::NoDisk => return Some(Verdict::CantTell(Why::NoDisk)),
        Answer::Odd => return Some(Verdict::CantTell(Why::Odd)),
        Answer::Silent | Answer::Open => {}
    }
    match own {
        OwnDisk::Waits(for_) if *for_ >= HANG => return Some(Verdict::Host { own: true }),
        _ if asked < HANG => return None,
        OwnDisk::Answers => {}
        OwnDisk::Fails => return Some(Verdict::CantTell(Why::Unclear)),
        // No verdict about a VM before the host's own disk has answered.
        OwnDisk::NotAsked | OwnDisk::Waits(_) => return unclear_in_the_end(asked),
    }
    let signals: Vec<&Signals> = looks.iter().filter_map(|l| l.signals.as_ref()).collect();
    let Some(moves) = moves(&signals) else {
        return unclear_in_the_end(asked);
    };
    let is_silent = (looks.iter())
        .filter(|l| last.at.duration_since(l.at) < HANG)
        .all(|l| l.answer == Answer::Silent);
    if moves.any() && !is_silent {
        return Some(Verdict::Slow);
    }
    // One look that shows the host at fault will do.
    let host = signals
        .iter()
        .any(|s| s.waits_for_disk || !s.firecracker_answers);
    if host || (moves.is_open && moves.completed == 0) {
        return Some(Verdict::Host { own: false });
    }
    if is_silent {
        return Some(Verdict::Silent);
    }
    if moves.is_open {
        return Some(Verdict::Slow);
    }
    match last.answer {
        Answer::Open if moves.seen_for >= SEEN_FOR => Some(Verdict::Guest),
        // Seen for too short a time, or it answered a moment ago.
        _ => unclear_in_the_end(asked),
    }
}

fn unclear_in_the_end(asked: Duration) -> Option<Verdict> {
    (asked >= LONGEST).then_some(Verdict::CantTell(Why::Unclear))
}

struct Moves {
    /// From the first look to the last.
    seen_for: Duration,
    completed: u64,
    /// Between two looks at least, as is the next.
    short_of_cpu: bool,
    works: bool,
    /// A request was open at some look, or the device keeps them all.
    is_open: bool,
}

impl Moves {
    fn any(&self) -> bool {
        self.short_of_cpu || self.completed > OWN_WRITES
    }
}

/// `None` if there are no two looks at one device, or one can't be compared with the others.
fn moves(signals: &[&Signals]) -> Option<Moves> {
    let device = |s: &Signals| s.device.clone();
    let (first, last) = (device(signals.first()?)?, device(signals.last()?)?);
    let mut moves = Moves {
        seen_for: signals.last()?.at.duration_since(signals.first()?.at),
        completed: last.completed.checked_sub(first.completed)?,
        short_of_cpu: false,
        works: false,
        is_open: false,
    };
    if signals.len() < 2 {
        return None;
    }
    for s in signals {
        let d = s.device.as_ref().filter(|d| d.number == first.number)?;
        moves.is_open |= d.open > 0 || d.is_suspended;
    }
    for pair in signals.windows(2) {
        let cpu = cpu_between(pair[0], pair[1])?;
        moves.short_of_cpu |= cpu.used + cpu.waited > SHORT_OF_CPU;
        moves.works |= cpu.used > AT_WORK;
    }
    Some(moves)
}

/// Shares of one CPU: a VM with several may use more than 1.
#[derive(Debug)]
pub(super) struct CpuShare {
    pub used: f64,
    pub waited: f64,
}

pub(super) fn cpu_between(a: &Signals, b: &Signals) -> Option<CpuShare> {
    let (then, now) = (a.cpu?, b.cpu?);
    let time = b.at.duration_since(a.at).as_micros() as f64;
    Some(CpuShare {
        used: now.used.checked_sub(then.used)? as f64 / time,
        waited: now.waited.checked_sub(then.waited)? as f64 / time,
    })
}

/// Whether the VM had CPU to spare, over [`SEEN_FOR`] at least. [`Verdict::Silent`] doesn't say so, and a VM
/// that uses all its CPU or waits for one may be silent too.
pub(super) fn had_cpu(signals: &[&Signals]) -> bool {
    moves(signals).is_some_and(|m| m.seen_for >= SEEN_FOR && !m.short_of_cpu)
}

/// Whether nothing moved between two looks, over [`SEEN_FOR`] at least, the VM had CPU to spare and nothing
/// was wrong with the host at any: what [`Verdict::Guest`] asks of the host's signals.
pub(super) fn fit_a_hang(signals: &[&Signals]) -> bool {
    moves(signals).is_some_and(|m| m.seen_for >= SEEN_FOR && !m.any() && !m.is_open)
        && (signals.iter()).all(|s| s.firecracker_answers && !s.waits_for_disk)
}

/// [`fit_a_hang`], and the VM did next to nothing: what the strict rule for databases asks for at every look.
pub(super) fn is_quiet(signals: &[&Signals]) -> bool {
    fit_a_hang(signals) && moves(signals).is_some_and(|m| !m.works)
}

#[cfg(test)]
#[path = "judge_tests.rs"]
pub(super) mod tests;
