//! The watchdog's pure decision: count each VM's consecutive unanswered probes and say when to
//! diagnose and restart it, with a back-off so a VM that keeps wedging can't restart-loop.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Consecutive unanswered probes before the watchdog acts. At one probe per
/// [`super::PROBE_EVERY`] this is about two minutes of silence: long enough that a GC pause, a
/// busy-but-alive app or one dropped packet never trips it, short enough that a wedged agent is
/// back in minutes rather than the seven hours of 2026-12-11.
pub(crate) const MISSES_TO_ACT: u32 = 4;

/// After a watchdog restart, the next one for the same project waits at least this long; each
/// further restart within [`BACKOFF_RESET`] doubles it, up to [`MAX_BACKOFF`]. A project whose new
/// VM wedges again at once is restarted a handful of times a day, not every two minutes.
pub(crate) const FIRST_BACKOFF: Duration = Duration::from_secs(10 * 60);
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(6 * 60 * 60);
/// A project that stays healthy this long after its last watchdog restart starts over at
/// [`FIRST_BACKOFF`].
pub(crate) const BACKOFF_RESET: Duration = Duration::from_secs(24 * 60 * 60);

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

#[derive(Debug, Default)]
struct ProjectHistory {
    last_restart: Option<Instant>,
    /// Watchdog restarts in the current back-off run.
    streak: u32,
}

/// Per-VM miss counters and per-project restart history.
#[derive(Debug, Default)]
pub(crate) struct Tracker {
    vms: HashMap<String, VmEntry>,
    history: HashMap<String, ProjectHistory>,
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
            return Verdict::Wait;
        }
        entry.misses = entry.misses.saturating_add(1);
        if entry.misses < MISSES_TO_ACT {
            return Verdict::Wait;
        }
        let history = self.history.entry(id.to_string()).or_default();
        if let Some(last) = history.last_restart {
            if now.duration_since(last) >= BACKOFF_RESET {
                history.streak = 0;
            } else {
                let until = last + backoff(history.streak);
                if now < until {
                    if entry.held_off_reported {
                        return Verdict::Wait;
                    }
                    entry.held_off_reported = true;
                    return Verdict::HoldOff { until };
                }
            }
        }
        Verdict::Restart
    }

    /// A watchdog restart of `id` was attempted at `now` (whether or not it succeeded: a failing
    /// restart backs off the same way).
    pub(crate) fn restarted(&mut self, id: &str, now: Instant) {
        let history = self.history.entry(id.to_string()).or_default();
        history.last_restart = Some(now);
        history.streak = history.streak.saturating_add(1);
        self.vms.remove(id);
    }

    /// Forget VMs that are no longer Running (hibernated, torn down). Restart history is kept, so
    /// a project can't dodge its back-off by hibernating in between.
    pub(crate) fn retain_vms(&mut self, running: &dyn Fn(&str) -> bool) {
        self.vms.retain(|id, _| running(id));
    }
}

/// The wait after `streak` watchdog restarts in a row: 10 min, 20 min, 40 min, … capped at 6 h.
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
    fn backoff_doubles_caps_and_resets() {
        assert_eq!(backoff(1), FIRST_BACKOFF);
        assert_eq!(backoff(2), FIRST_BACKOFF * 2);
        assert_eq!(backoff(3), FIRST_BACKOFF * 4);
        assert_eq!(backoff(50), MAX_BACKOFF);
        let mut t = Tracker::default();
        let t0 = Instant::now();
        for _ in 0..5 {
            t.restarted("p", t0);
        }
        // A day later the streak is forgiven: acting again needs no wait.
        let later = t0 + BACKOFF_RESET;
        assert_eq!(*silent(&mut t, "p", 9, later, MISSES_TO_ACT).last().unwrap(), Verdict::Restart);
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
