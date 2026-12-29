//! How many requests a project gets, whatever they ask for: a flood of made-up names costs its
//! project's turn, and nobody else's.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

/// Drop the projects that asked nothing lately once there are this many. Names come from visitors.
const PRUNE_AT: usize = 4096;

pub(super) struct Requests {
    per_sec: f64,
    burst: f64,
    projects: Mutex<HashMap<String, Bucket>>,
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
            projects: Mutex::default(),
        }
    }

    /// `false`: too many requests.
    pub(super) fn turn(&self, project: &str) -> bool {
        self.turn_at(project, Instant::now())
    }

    fn refilled(&self, b: &Bucket, now: Instant) -> f64 {
        let since = now.saturating_duration_since(b.at).as_secs_f64();
        (b.left + since * self.per_sec).min(self.burst)
    }

    fn turn_at(&self, project: &str, now: Instant) -> bool {
        let mut all = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        if !all.contains_key(project) {
            if all.len() >= PRUNE_AT {
                // Full again: the same as a new one.
                all.retain(|_, b| self.refilled(b, now) < self.burst);
            }
            let fresh = Bucket {
                left: self.burst,
                at: now,
            };
            all.insert(project.to_string(), fresh);
        }
        let Some(b) = all.get_mut(project) else {
            return false;
        };
        b.left = self.refilled(b, now);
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
        assert_eq!(r.projects.lock().unwrap().len(), 2);
        assert!(r.turn_at("busy", later));
        assert!(!r.turn_at("busy", later));
    }
}
