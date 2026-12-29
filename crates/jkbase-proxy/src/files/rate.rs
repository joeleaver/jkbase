//! How many requests a project gets, whatever they ask for: a flood of made-up names costs its
//! project's turn, and nobody else's. And how many of them look into the store at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Drop the projects that asked nothing lately once there are this many. Names come from visitors.
const PRUNE_AT: usize = 4096;

pub(super) struct Requests {
    per_sec: f64,
    burst: f64,
    lookups: usize,
    projects: Mutex<HashMap<String, Bucket>>,
}

struct Bucket {
    left: f64,
    at: Instant,
    lookups: Arc<Semaphore>,
}

/// A request let through.
pub(super) struct Turn {
    lookups: Arc<Semaphore>,
}

impl Turn {
    /// A lookup in the store, once the project has one free. How many wait is bounded: each holds a
    /// body permit.
    pub(super) async fn lookup(self) -> Option<OwnedSemaphorePermit> {
        // Never closed, so always `Some`.
        self.lookups.acquire_owned().await.ok()
    }
}

impl Requests {
    pub(super) fn new(per_sec: u32, burst: u32, lookups: usize) -> Self {
        Self {
            per_sec: f64::from(per_sec),
            burst: f64::from(burst),
            lookups,
            projects: Mutex::default(),
        }
    }

    /// `None`: too many requests.
    pub(super) fn turn(&self, project: &str) -> Option<Turn> {
        self.turn_at(project, Instant::now())
    }

    fn refilled(&self, b: &Bucket, now: Instant) -> f64 {
        let since = now.saturating_duration_since(b.at).as_secs_f64();
        (b.left + since * self.per_sec).min(self.burst)
    }

    fn turn_at(&self, project: &str, now: Instant) -> Option<Turn> {
        let mut all = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        if !all.contains_key(project) {
            if all.len() >= PRUNE_AT {
                // Full again and no lookup in flight: the same as a new one.
                all.retain(|_, b| {
                    Arc::strong_count(&b.lookups) > 1 || self.refilled(b, now) < self.burst
                });
            }
            let fresh = Bucket {
                left: self.burst,
                at: now,
                lookups: Arc::new(Semaphore::new(self.lookups)),
            };
            all.insert(project.to_string(), fresh);
        }
        let b = all.get_mut(project)?;
        b.left = self.refilled(b, now);
        b.at = now;
        if b.left < 1.0 {
            return None;
        }
        b.left -= 1.0;
        Some(Turn {
            lookups: b.lookups.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn each_project_has_its_own_requests_and_they_come_back() {
        let r = Requests::new(2, 3, 1);
        let t = Instant::now();
        let got = |p, at| (0..5).filter(|_| r.turn_at(p, at).is_some()).count();
        assert_eq!(got("a", t), 3);
        assert_eq!(got("a", t), 0);
        assert_eq!(got("b", t), 3);
        assert_eq!(got("a", t + Duration::from_secs(1)), 2);
        assert_eq!(got("a", t + Duration::from_secs(60)), 3, "never more");
    }

    #[test]
    fn invented_names_are_forgotten_and_an_exhausted_project_is_not() {
        let r = Requests::new(1, 2, 1);
        let t = Instant::now();
        while r.turn_at("busy", t).is_some() {}
        for n in 0..PRUNE_AT {
            r.turn_at(&format!("n{n}"), t);
        }
        // Theirs are full again by now, and `busy` is short of one.
        let later = t + Duration::from_millis(1500);
        r.turn_at("one-more", later);
        assert_eq!(r.projects.lock().unwrap().len(), 2);
        assert!(r.turn_at("busy", later).is_some());
        assert!(r.turn_at("busy", later).is_none());
    }

    #[tokio::test]
    async fn lookups_past_the_projects_own_wait() {
        let r = Requests::new(9, 9, 1);
        let held = r.turn("a").unwrap().lookup().await;
        let wait = r.turn("a").unwrap().lookup();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), wait)
                .await
                .is_err()
        );
        assert!(r.turn("b").unwrap().lookup().await.is_some());
        drop(held);
        assert!(r.turn("a").unwrap().lookup().await.is_some());
    }
}
