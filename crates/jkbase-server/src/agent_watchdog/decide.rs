//! The watchdog's pure decision: count each VM's consecutive unanswered probes and say when to
//! diagnose and restart it, with a back-off so a VM that keeps wedging can't restart-loop.

use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;

/// Consecutive unanswered probes before the watchdog acts. At one probe per
/// [`super::PROBE_EVERY`] this is about two minutes of silence: long enough that a GC pause, a
/// busy-but-alive app or one dropped packet never trips it, short enough that a wedged agent is
/// back in minutes rather than the seven hours of 2026-12-11.
pub(crate) const MISSES_TO_ACT: u32 = 4;

/// After a watchdog restart, the next one for the same project waits at least this long, counted
/// from that restart; each further one doubles it, up to [`MAX_BACKOFF`], until the project has
/// [recovered](RECOVERED_ANSWERS). A restart costs the host a metadata image and a cold boot: an app
/// that wedges again at once gets one an hour, not one every few minutes.
pub(crate) const FIRST_BACKOFF: Duration = Duration::from_secs(10 * 60);
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(60 * 60);

/// Answered probes, with no miss between them, after which a project has recovered: its next
/// silence is a new one, acted on at once. At one probe per [`super::PROBE_EVERY`] about 15 minutes
/// awake. Counted in probes, not read off a clock: time asleep, or that this process didn't probe
/// in, is no evidence of health.
pub(crate) const RECOVERED_ANSWERS: u32 = 30;

/// What the watchdog does about one VM after one probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Answered, or not silent long enough yet.
    Wait,
    /// Silent for [`MISSES_TO_ACT`] probes: record diagnostics and restart it.
    Restart,
    /// Silent, but restarted too recently: record diagnostics only (once per silence) and leave
    /// it until the back-off ends.
    HoldOff { until: Instant },
}

#[derive(Debug)]
struct VmEntry {
    /// The VM incarnation the misses were counted against: a new VM (restart, redeploy, wake)
    /// starts from zero.
    incarnation: u64,
    misses: u32,
    /// The current silence has already been reported under a [`Verdict::HoldOff`].
    held_off_reported: bool,
}

/// A project the watchdog restarted and that hasn't recovered since.
#[derive(Debug)]
struct Unrecovered {
    last_restart: Instant,
    /// Watchdog restarts since it was last well.
    streak: u32,
    /// Probes answered since its last restart or miss. Kept over a sleep, which neither adds to
    /// them nor undoes them: an app that is never awake for long can recover too.
    answers: u32,
}

/// Per-VM miss counters and per-project restart history. In memory only: a server restart forgives
/// every back-off, which costs one early restart per wedged app.
#[derive(Debug, Default)]
pub(crate) struct Tracker {
    vms: HashMap<String, VmEntry>,
    unrecovered: HashMap<String, Unrecovered>,
}

impl Tracker {
    /// Record one probe of `id`'s VM `incarnation` at `now`.
    pub(crate) fn observe(&mut self, id: &str, incarnation: u64, answered: bool, now: Instant) -> Verdict {
        let entry = self.vms.entry(id.to_string()).or_insert(VmEntry {
            incarnation,
            misses: 0,
            held_off_reported: false,
        });
        if entry.incarnation != incarnation {
            *entry = VmEntry {
                incarnation,
                misses: 0,
                held_off_reported: false,
            };
        }
        if answered {
            entry.misses = 0;
            entry.held_off_reported = false;
            if let Some(project) = self.unrecovered.get_mut(id) {
                project.answers += 1;
                if project.answers >= RECOVERED_ANSWERS {
                    self.unrecovered.remove(id);
                }
            }
            return Verdict::Wait;
        }
        let project = self.unrecovered.get_mut(id).map(|project| {
            project.answers = 0;
            &*project
        });
        entry.misses = entry.misses.saturating_add(1);
        if entry.misses < MISSES_TO_ACT {
            return Verdict::Wait;
        }
        if let Some(project) = project {
            let until = project.last_restart + backoff(project.streak);
            if now < until {
                if entry.held_off_reported {
                    return Verdict::Wait;
                }
                entry.held_off_reported = true;
                return Verdict::HoldOff { until };
            }
        }
        Verdict::Restart
    }

    /// A watchdog restart of `id` was attempted at `now` (whether or not it succeeded: a failing
    /// restart backs off the same way).
    pub(crate) fn restarted(&mut self, id: &str, now: Instant) {
        let streak = self.streak(id).saturating_add(1);
        self.unrecovered.insert(
            id.to_string(),
            Unrecovered {
                last_restart: now,
                streak,
                answers: 0,
            },
        );
        self.vms.remove(id);
    }

    /// Watchdog restarts of `id` since it was last well.
    pub(crate) fn streak(&self, id: &str) -> u32 {
        self.unrecovered.get(id).map_or(0, |project| project.streak)
    }

    /// Forget VMs that are no longer Running (hibernated, torn down). Restart history is kept, so
    /// a project can't dodge its back-off by hibernating in between.
    pub(crate) fn retain_vms(&mut self, running: &dyn Fn(&str) -> bool) {
        self.vms.retain(|id, _| running(id));
    }
}

/// The wait after `streak` watchdog restarts in a row: 10 min, 20 min, 40 min, … capped at 1 h.
fn backoff(streak: u32) -> Duration {
    let doublings = streak.saturating_sub(1).min(16);
    FIRST_BACKOFF
        .saturating_mul(1u32 << doublings)
        .min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn silent(t: &mut Tracker, id: &str, inc: u64, from: Instant, probes: u32) -> Vec<Verdict> {
        (0..probes)
            .map(|i| t.observe(id, inc, false, from + Duration::from_secs(30 * u64::from(i))))
            .collect()
    }

    #[test]
    fn acts_only_after_enough_consecutive_misses() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let v = silent(&mut t, "p", 1, t0, MISSES_TO_ACT);
        assert!(v[..v.len() - 1].iter().all(|v| *v == Verdict::Wait));
        assert_eq!(*v.last().unwrap(), Verdict::Restart);
    }

    #[test]
    fn an_answer_resets_the_count() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        silent(&mut t, "p", 1, t0, MISSES_TO_ACT - 1);
        assert_eq!(t.observe("p", 1, true, t0), Verdict::Wait);
        let v = silent(&mut t, "p", 1, t0, MISSES_TO_ACT - 1);
        assert!(v.iter().all(|v| *v == Verdict::Wait), "{v:?}");
    }

    #[test]
    fn a_new_incarnation_starts_from_zero() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        silent(&mut t, "p", 1, t0, MISSES_TO_ACT - 1);
        // The VM was replaced (redeploy/wake): its predecessor's misses don't count.
        assert_eq!(t.observe("p", 2, false, t0), Verdict::Wait);
    }

    #[test]
    fn misses_are_counted_per_vm() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        for _ in 0..MISSES_TO_ACT - 1 {
            t.observe("a", 1, false, t0);
            t.observe("b", 2, true, t0);
        }
        assert_eq!(t.observe("b", 2, false, t0), Verdict::Wait);
        assert_eq!(t.observe("a", 1, false, t0), Verdict::Restart);
    }

    #[test]
    fn a_rewedged_project_backs_off_and_reports_once() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        assert_eq!(*silent(&mut t, "p", 1, t0, MISSES_TO_ACT).last().unwrap(), Verdict::Restart);
        t.restarted("p", t0);
        // The new VM wedges straight away: diagnose once, don't restart inside the back-off.
        let t1 = t0 + Duration::from_secs(60);
        let v = silent(&mut t, "p", 2, t1, MISSES_TO_ACT + 3);
        assert_eq!(
            v[MISSES_TO_ACT as usize - 1],
            Verdict::HoldOff { until: t0 + FIRST_BACKOFF }
        );
        assert!(v[MISSES_TO_ACT as usize..].iter().all(|v| *v == Verdict::Wait), "{v:?}");
        // Once the back-off is over, it is restarted again.
        assert_eq!(t.observe("p", 2, false, t0 + FIRST_BACKOFF), Verdict::Restart);
    }

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff(1), FIRST_BACKOFF);
        assert_eq!(backoff(2), FIRST_BACKOFF * 2);
        assert_eq!(backoff(3), FIRST_BACKOFF * 4);
        assert_eq!(backoff(4), MAX_BACKOFF);
        assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    }

    /// `n` answers of `id`'s VM `inc`, all at `now`: recovery counts probes, not time.
    fn answers(t: &mut Tracker, id: &str, inc: u64, now: Instant, n: u32) {
        for _ in 0..n {
            assert_eq!(t.observe(id, inc, true, now), Verdict::Wait);
        }
    }

    #[test]
    fn enough_answers_in_a_row_forgive_the_streak() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        for _ in 0..5 {
            t.restarted("p", t0);
        }
        answers(&mut t, "p", 1, t0, RECOVERED_ANSWERS - 1);
        assert_eq!(t.streak("p"), 5);
        // One miss and it starts over.
        assert_eq!(t.observe("p", 1, false, t0), Verdict::Wait);
        answers(&mut t, "p", 1, t0, RECOVERED_ANSWERS - 1);
        assert_eq!(t.streak("p"), 5);
        answers(&mut t, "p", 1, t0, 1);
        assert_eq!(t.streak("p"), 0);
        assert_eq!(*silent(&mut t, "p", 1, t0, MISSES_TO_ACT).last().unwrap(), Verdict::Restart);
    }

    #[test]
    fn time_without_answers_forgives_nothing() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        t.restarted("p", t0);
        t.restarted("p", t0);
        // Two answers days apart (asleep, or this process stood still) are two answers.
        answers(&mut t, "p", 1, t0, 1);
        let later = t0 + Duration::from_secs(3 * 24 * 60 * 60);
        answers(&mut t, "p", 1, later, 1);
        assert_eq!(t.streak("p"), 2);
    }

    #[test]
    fn a_sleep_neither_adds_to_the_answers_nor_undoes_them() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        t.restarted("p", t0);
        answers(&mut t, "p", 1, t0, RECOVERED_ANSWERS - 1);
        t.retain_vms(&|_| false);
        assert_eq!(t.streak("p"), 1);
        // Awake again, as a new incarnation.
        answers(&mut t, "p", 2, t0, 1);
        assert_eq!(t.streak("p"), 0);
    }

    #[test]
    fn hibernating_doesnt_reset_the_backoff() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        t.restarted("p", t0);
        t.retain_vms(&|_| false);
        let v = silent(&mut t, "p", 3, t0 + Duration::from_secs(60), MISSES_TO_ACT);
        assert!(matches!(v.last(), Some(Verdict::HoldOff { .. })), "{v:?}");
    }
}
