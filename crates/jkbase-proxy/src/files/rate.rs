//! How many requests a project gets, whatever they ask for: a flood of made-up names costs its
//! project's turn, and nobody else's.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Drop the projects that asked nothing lately once there are this many. Names come from visitors.
const PRUNE_AT: usize = 4096;

/// How much more a project with a limit of its own gets at once than in a second.
const BURST_SECONDS: f64 = 10.0;

pub(super) struct Requests {
    per_sec: f64,
    burst: f64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The requests a second of the projects that have a limit of their own.
    own: HashMap<String, u32>,
    projects: HashMap<String, Bucket>,
}

struct Bucket {
    left: f64,
    at: Instant,
}

impl Requests {
    pub(super) fn new(per_sec: u32, burst: u32) -> Self {
        Self {
            per_sec: f64::from(per_sec),
            burst: f64::from(burst),
            state: Mutex::default(),
        }
    }

    /// The projects with a limit of their own, all of them; the rest have the default.
    pub(super) fn set_own(&self, own: HashMap<String, u32>) {
        self.state().own = own;
    }

    pub(super) fn own(&self, project: &str) -> Option<u32> {
        self.state().own.get(project).copied()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `false`: too many requests.
    pub(super) fn turn(&self, project: &str) -> bool {
        self.turn_at(project, Instant::now())
    }

    /// A project's requests a second, and at once.
    fn rate(&self, own: &HashMap<String, u32>, project: &str) -> (f64, f64) {
        own.get(project).map_or((self.per_sec, self.burst), |&n| {
            (f64::from(n), f64::from(n) * BURST_SECONDS)
        })
    }

    fn turn_at(&self, project: &str, now: Instant) -> bool {
        let refilled = |b: &Bucket, (per_sec, burst): (f64, f64)| {
            let since = now.saturating_duration_since(b.at).as_secs_f64();
            (b.left + since * per_sec).min(burst)
        };
        let mut state = self.state();
        let State { own, projects } = &mut *state;
        let rate = self.rate(own, project);
        if !projects.contains_key(project) {
            if projects.len() >= PRUNE_AT {
                // Full again: the same as a new one.
                projects.retain(|p, b| {
                    let rate = self.rate(own, p);
                    refilled(b, rate) < rate.1
                });
            }
            let fresh = Bucket {
                left: rate.1,
                at: now,
            };
            projects.insert(project.to_string(), fresh);
        }
        let Some(b) = projects.get_mut(project) else {
            return false;
        };
        b.left = refilled(b, rate);
        b.at = now;
        let any = b.left >= 1.0;
        if any {
            b.left -= 1.0;
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn each_project_has_its_own_requests_and_they_come_back() {
        let r = Requests::new(2, 3);
        let t = Instant::now();
        let got = |p, at| (0..5).filter(|_| r.turn_at(p, at)).count();
        assert_eq!(got("a", t), 3);
        assert_eq!(got("a", t), 0);
        assert_eq!(got("b", t), 3);
        assert_eq!(got("a", t + Duration::from_secs(1)), 2);
        assert_eq!(got("a", t + Duration::from_secs(60)), 3, "never more");
    }

    #[test]
    fn invented_names_are_forgotten_and_an_exhausted_project_is_not() {
        let r = Requests::new(1, 2);
        let t = Instant::now();
        while r.turn_at("busy", t) {}
        for n in 0..PRUNE_AT {
            r.turn_at(&format!("n{n}"), t);
        }
        // Theirs are full again by now, and `busy` is short of one.
        let later = t + Duration::from_millis(1500);
        r.turn_at("one-more", later);
        assert_eq!(r.state().projects.len(), 2);
        assert!(r.turn_at("busy", later));
        assert!(!r.turn_at("busy", later));
    }
}
