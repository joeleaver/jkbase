//! What is remembered of each VM between two checks: when it is asked next, what was said of it, and how
//! often. Pure. It decides about lines, reports and counts, and about nothing else.

use super::check::{Before, Outcome};
use super::judge::{Verdict, Why};
use super::steps::Went;
use crate::platform::unix_now;
use crate::vm_identity::{VmRole, restarted_by_watchdog, split_vm_id};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::Instant;

const MIN: Duration = Duration::from_secs(60);
/// Between two checks of a VM.
pub(super) const EVERY: Duration = Duration::from_secs(5 * 60);
/// After one that found something amiss.
pub(super) const IN_DOUBT: Duration = Duration::from_secs(30);
/// A VM whose device is busy is asked all the same after this.
pub(super) const AT_LEAST: Duration = Duration::from_secs(60 * 60);
/// A VM that just started has better to do.
pub(super) const BOOT_GRACE: Duration = MIN;
/// How long a slow disk is nobody's news, and a database quiet before it counts as hung.
pub(super) const LASTS: Duration = Duration::from_secs(10 * 60);
/// Lines in an hour, for one VM.
pub(super) const LINES: u32 = 6;
/// How often one hang's report is tried.
pub(super) const REPORT_TRIES: u32 = 3;
pub(super) const HOUR: Duration = Duration::from_secs(60 * 60);

/// What a line is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Slow,
    Host,
    Guest,
    Silent,
    Failed,
    Untried,
}

impl Kind {
    pub(super) fn word(self) -> &'static str {
        match self {
            Kind::Slow => "slow",
            Kind::Host => "host",
            Kind::Guest => "guest",
            Kind::Silent => "silent",
            Kind::Failed => "error",
            Kind::Untried => "untried",
        }
    }
}

/// What to say after a check.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Say {
    /// `Some(None)`: it is well again.
    pub line: Option<Option<Kind>>,
    /// Lines kept back before this one.
    pub unsaid: u32,
    pub report: bool,
    /// The strict rule for databases would have restarted it.
    pub would_restart: bool,
}

/// At most [`LINES`] an hour.
#[derive(Debug, Clone)]
pub(super) struct Limit {
    hour: Instant,
    lines: u32,
    unsaid: u32,
}

impl Limit {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            hour: now,
            lines: 0,
            unsaid: 0,
        }
    }

    /// The number of lines kept back since the last one, if there may be one now.
    pub(super) fn may_say(&mut self, now: Instant) -> Option<u32> {
        if self.is_over(now) {
            (self.hour, self.lines) = (now, 0);
        }
        if self.lines == LINES {
            self.unsaid = self.unsaid.saturating_add(1);
            return None;
        }
        self.lines += 1;
        Some(std::mem::take(&mut self.unsaid))
    }

    fn is_over(&self, now: Instant) -> bool {
        now.duration_since(self.hour) >= HOUR
    }
}

/// The report of the hang that was last said, until something else is said.
#[derive(Default)]
struct Report {
    tries: u32,
    /// The last try came to nothing.
    failed: bool,
    /// Where it is, once it is written.
    path: Option<PathBuf>,
}

impl Report {
    fn try_it(&mut self) -> bool {
        self.failed = false;
        self.tries += 1;
        true
    }
}

struct Record {
    incarnation: u64,
    due: Instant,
    is_asked: bool,
    /// When the agent last had the question, not only the device a look.
    asked: Option<Instant>,
    before: Before,
    said: Option<Kind>,
    /// What was said is over, and the limit kept that back: the same again is news.
    is_over: bool,
    report: Report,
    slow_since: Option<Instant>,
    quiet_since: Option<Instant>,
    is_counted: bool,
    /// By the host, as far as is known.
    is_held_up: bool,
}

/// Since the last daily line.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Day {
    pub verdicts: BTreeMap<&'static str, u64>,
    pub slowest: Duration,
    pub would_restart: u64,
    pub unsaid: u64,
    /// The steps taken, and those that healed the VM.
    pub steps: BTreeMap<&'static str, u64>,
    pub healed_by: BTreeMap<&'static str, u64>,
}

pub(super) struct Records {
    vms: HashMap<String, Record>,
    /// Outlives the VM by an hour: one that starts again and again gets no more lines for it.
    limits: HashMap<String, Limit>,
    day: Day,
    day_number: u64,
}

impl Records {
    pub(super) fn new() -> Self {
        Self {
            vms: HashMap::new(),
            limits: HashMap::new(),
            day: Day::default(),
            day_number: unix_now() / 86_400,
        }
    }

    /// Every VM is a new one. The day's counts and the limits on lines stay.
    pub(super) fn forget_vms(&mut self) {
        self.vms.clear();
    }

    /// Which of the `running` VMs to ask now. One is in it once until [`Self::note`] or
    /// [`Self::given_up`]. Whatever doesn't run any more is forgotten. `spread`: a random part of what it
    /// is given.
    pub(super) fn due(
        &mut self,
        running: &[(String, u64)],
        now: Instant,
        spread: impl Fn(Duration) -> Duration,
    ) -> Vec<(String, Before)> {
        let there: HashSet<&String> = running.iter().map(|(id, _)| id).collect();
        // One that is being asked stays until its asker is back: there is never a second one.
        self.vms.retain(|id, r| r.is_asked || there.contains(id));
        self.limits
            .retain(|id, l| there.contains(id) || !l.is_over(now));
        let mut due = vec![];
        for (id, incarnation) in running {
            let new = || Record {
                incarnation: *incarnation,
                due: now + BOOT_GRACE + spread(EVERY),
                is_asked: false,
                asked: None,
                before: Before::default(),
                said: None,
                is_over: false,
                report: Report::default(),
                slow_since: None,
                quiet_since: None,
                is_counted: false,
                is_held_up: false,
            };
            let r = self.vms.entry(id.clone()).or_insert_with(new);
            if r.is_asked {
                continue;
            }
            if r.incarnation != *incarnation {
                *r = new();
            }
            if r.due > now {
                continue;
            }
            r.is_asked = true;
            let mut before = r.before.clone();
            if r.asked.is_none_or(|a| now.duration_since(a) >= AT_LEAST) {
                before.unless_busy = None;
            }
            due.push((id.clone(), before));
        }
        due
    }

    /// Its asker is gone without an answer.
    pub(super) fn given_up(&mut self, id: &str, now: Instant) {
        self.note(
            id,
            &Outcome::of(Verdict::CantTell(Why::Unclear)),
            now,
            |_| Duration::ZERO,
        );
    }

    pub(super) fn note(
        &mut self,
        id: &str,
        o: &Outcome,
        now: Instant,
        spread: impl Fn(Duration) -> Duration,
    ) -> Say {
        let mut say = Say::default();
        let (word, kind) = meaning(&o.verdict);
        *self.day.verdicts.entry(word).or_default() += 1;
        if o.verdict == Verdict::Well {
            self.day.slowest = self.day.slowest.max(o.took);
        }
        let Some(r) = self.vms.get_mut(id) else {
            return say;
        };
        r.is_asked = false;
        if o.verdict != Verdict::Busy {
            r.asked = Some(now);
        }
        r.before = Before {
            unless_busy: o.device.clone(),
            signals: None,
        };
        let is_amiss = matches!(
            o.verdict,
            Verdict::Slow | Verdict::Host { .. } | Verdict::Guest | Verdict::Silent
        );
        r.due = match is_amiss {
            true => {
                r.before.signals = o.last_signals().cloned();
                now + IN_DOUBT
            }
            // Around the five minutes, so that VMs that start together drift apart.
            false => now + EVERY - EVERY / 10 + spread(EVERY / 5),
        };

        match o.verdict {
            Verdict::Host { own: false } => r.is_held_up = true,
            // Doubt takes nothing back.
            Verdict::Host { own: true } | Verdict::CantTell(_) => {}
            _ => r.is_held_up = false,
        }
        if o.verdict != Verdict::Slow {
            r.slow_since = None;
        }
        let is_new = r.said != kind || r.is_over;
        let news = match kind {
            Some(Kind::Slow) => {
                let since = *r.slow_since.get_or_insert(now);
                (now.duration_since(since) >= LASTS && is_new).then_some(kind)
            }
            Some(_) => is_new.then_some(kind),
            None if matches!(o.verdict, Verdict::Well | Verdict::Busy) => {
                r.said.is_some().then_some(None)
            }
            None => None,
        };

        let role = split_vm_id(id).1;
        let has_report = match o.verdict {
            Verdict::Guest => true,
            // The watchdog writes its own about those it restarts.
            Verdict::Silent => !restarted_by_watchdog(role),
            _ => false,
        };
        if has_report && r.report.failed && r.report.tries < REPORT_TRIES {
            say.report = r.report.try_it();
        }

        let is_db = match role {
            VmRole::Db => true,
            VmRole::App | VmRole::Mail => false,
        };
        let hangs = matches!(o.verdict, Verdict::Guest | Verdict::Silent) && o.is_quiet;
        if is_db && hangs {
            let since = *r.quiet_since.get_or_insert(now);
            if now.duration_since(since) >= LASTS && !r.is_counted {
                r.is_counted = true;
                self.day.would_restart += 1;
                say.would_restart = true;
            }
        } else {
            (r.quiet_since, r.is_counted) = (None, false);
        }

        if news.is_none() && !say.would_restart {
            return say;
        }
        let limit = (self.limits)
            .entry(id.into())
            .or_insert_with(|| Limit::new(now));
        // From one of these two to the other it is still the same hang.
        let ends_hang = news.is_some_and(|n| !matches!(n, Some(Kind::Guest | Kind::Silent)));
        if ends_hang {
            r.report = Report::default();
        }
        let Some(unsaid) = limit.may_say(now) else {
            self.day.unsaid += 1;
            r.is_over |= ends_hang;
            // As it isn't said, the next check has it still to say.
            return Say {
                report: say.report,
                ..Say::default()
            };
        };
        if let Some(what) = news {
            (r.said, r.is_over) = (what, false);
            // One hang, one report.
            if has_report && r.report.tries == 0 {
                say.report = r.report.try_it();
            }
        }
        say.line = news;
        say.unsaid = unsaid;
        say
    }

    /// The report that [`Self::note`] asked for is at `path`, or came to nothing.
    pub(super) fn reported(&mut self, id: &str, incarnation: u64, path: Option<PathBuf>) {
        let r = self.vms.get_mut(id);
        if let Some(r) = r.filter(|r| r.incarnation == incarnation && r.report.tries > 0) {
            r.report.failed = path.is_none();
            r.report.path = path;
        }
    }

    /// The report of the hang that goes on.
    pub(super) fn report_of(&self, id: &str) -> Option<PathBuf> {
        self.vms.get(id)?.report.path.clone()
    }

    /// Nobody else asks it until [`Self::note`] or [`Self::stepped`].
    pub(super) fn hold(&mut self, id: &str) {
        if let Some(r) = self.vms.get_mut(id) {
            r.is_asked = true;
        }
    }

    /// Steps were taken for it, or none after all. What the last check found is still to be noted.
    pub(super) fn stepped(&mut self, id: &str, went: &Went, now: Instant) {
        for s in &went.steps {
            *self.day.steps.entry(s.word()).or_default() += 1;
        }
        if let Some(s) = went.healed_by {
            *self.day.healed_by.entry(s.word()).or_default() += 1;
        }
        if let Some(r) = self.vms.get_mut(id) {
            (r.is_asked, r.due) = (false, now + IN_DOUBT);
        }
    }

    /// How many VMs the host holds up.
    pub(super) fn held_up(&self) -> usize {
        self.vms.values().filter(|r| r.is_held_up).count()
    }

    /// The counts so far, once the day is over.
    pub(super) fn day_over(&mut self, unix: u64) -> Option<Day> {
        let today = unix / 86_400;
        if today == self.day_number {
            return None;
        }
        self.day_number = today;
        Some(std::mem::take(&mut self.day))
    }

    /// Every VM known, as if its time had come.
    #[cfg(test)]
    pub(super) fn hurry(&mut self) {
        self.vms.values_mut().for_each(|r| r.due = Instant::now());
    }

    #[cfg(test)]
    pub(super) fn sizes(&self) -> (usize, usize) {
        (self.vms.len(), self.limits.len())
    }
}

/// Its name in the counts, and what a line would be about.
fn meaning(v: &Verdict) -> (&'static str, Option<Kind>) {
    match v {
        Verdict::Well => ("well", None),
        Verdict::Busy => ("busy", None),
        Verdict::Slow => ("slow", Some(Kind::Slow)),
        // The host's own alert says it.
        Verdict::Host { own: true } => ("host", None),
        Verdict::Host { own: false } => ("host", Some(Kind::Host)),
        Verdict::Guest => ("guest", Some(Kind::Guest)),
        Verdict::Silent => ("silent", Some(Kind::Silent)),
        Verdict::Failed(_) => ("error", Some(Kind::Failed)),
        Verdict::CantTell(Why::Untried(_)) => ("untried", Some(Kind::Untried)),
        Verdict::CantTell(_) => ("can't tell", None),
    }
}

#[cfg(test)]
#[path = "records_tests.rs"]
mod tests;
