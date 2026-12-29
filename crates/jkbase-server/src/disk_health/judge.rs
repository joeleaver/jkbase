//! What the looks at one VM add up to: pure, and one for all roles. Doubt goes to the milder verdict.

use jkbase_substrate::device_io::DeviceIo;
use std::time::Duration;
use tokio::time::Instant;

/// A question that isn't done for this long may be a hang. Single commits stall for up to 14 s on a slow
/// disk.
pub(super) const HANG: Duration = Duration::from_secs(30);
/// When a check ends that comes to no verdict.
pub(super) const LONGEST: Duration = Duration::from_secs(60);
/// More than a hundredth of one CPU is work.
const IDLE_CPU: f64 = 0.01;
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

/// The host's own signals for one VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Signals {
    pub at: Instant,
    pub device: Option<DeviceIo>,
    /// CPU time used so far.
    pub cpu_usec: Option<u64>,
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
        Answer::Open => Some(Verdict::Guest),
        // It answered a moment ago.
        _ => unclear_in_the_end(asked),
    }
}

fn unclear_in_the_end(asked: Duration) -> Option<Verdict> {
    (asked >= LONGEST).then_some(Verdict::CantTell(Why::Unclear))
}

struct Moves {
    completed: u64,
    works: bool,
    /// A request was open at some look, or the device keeps them all.
    is_open: bool,
}

impl Moves {
    fn any(&self) -> bool {
        self.works || self.completed > OWN_WRITES
    }
}

/// `None` if there are no two looks at one device, or one can't be compared with the others.
fn moves(signals: &[&Signals]) -> Option<Moves> {
    let device = |s: &Signals| s.device.clone();
    let (first, last) = (device(signals.first()?)?, device(signals.last()?)?);
    let mut moves = Moves {
        completed: last.completed.checked_sub(first.completed)?,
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
        let used = pair[1].cpu_usec?.checked_sub(pair[0].cpu_usec?)?;
        let time = pair[1].at.duration_since(pair[0].at);
        moves.works |= used as f64 > time.as_micros() as f64 * IDLE_CPU;
    }
    Some(moves)
}

/// Whether nothing moved between two looks and nothing was wrong with the host at any: what the strict
/// rule for databases asks for at every look.
pub(super) fn is_quiet(signals: &[&Signals]) -> bool {
    moves(signals).is_some_and(|m| !m.any() && !m.is_open)
        && (signals.iter()).all(|s| s.firecracker_answers && !s.waits_for_disk)
}

#[cfg(test)]
#[path = "judge_tests.rs"]
pub(super) mod tests;
