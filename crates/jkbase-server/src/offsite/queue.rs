//! Database copies waiting for the off-host job: **one slot per project, newest wins**.
//!
//! On-demand backups are unlimited, so a bounded FIFO that drops on full lets one tenant keep it
//! full and starve everyone else's nightly copies. Keyed by project, a tenant flooding offers
//! only replaces its own pending copy; every other project's stays queued for the next round.
//! The map is bounded by the number of projects, and the per-tenant daily cap
//! (`Store::may_send_backup_copy`) still decides what is actually sent.

use super::worker::DbCopy;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[derive(Default)]
pub(crate) struct Queue {
    pending: Mutex<HashMap<String, DbCopy>>,
    wake: Notify,
}

impl Queue {
    pub(crate) fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Queue `copy` in its project's slot, replacing an older one there. Never blocks.
    pub(crate) fn offer(&self, copy: DbCopy) {
        {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            match pending.get(&copy.project_id) {
                Some(queued) if queued.taken_unix > copy.taken_unix => return,
                _ => {
                    pending.insert(copy.project_id.clone(), copy);
                }
            }
        }
        self.wake.notify_one();
    }

    /// Take the copy with the smallest tar, the oldest data first among equals: under the read limit
    /// a large one takes hours, which the others needn't wait. One whose tar is gone counts as
    /// empty: it ends at once.
    pub(crate) fn take_smallest(&self) -> Option<DbCopy> {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        let size = |c: &DbCopy| std::fs::metadata(&c.tar).map_or(0, |m| m.len());
        let next = pending
            .values()
            .min_by_key(|c| (size(c), c.taken_unix))?
            .project_id
            .clone();
        pending.remove(&next)
    }

    /// Resolves once something is offered (at once if an offer came since the last wait).
    pub(crate) async fn wait(&self) {
        self.wake.notified().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(project: &str, taken_unix: u64) -> DbCopy {
        DbCopy {
            backup_id: "b".into(),
            project_id: project.into(),
            generation: "g".into(),
            db_incarnation: "i".into(),
            tar: format!("/nowhere/{project}-{taken_unix}.tar").into(),
            tar_sha256: String::new(),
            taken_unix,
        }
    }

    #[test]
    fn one_project_flooding_keeps_one_slot_and_newest_wins() {
        let q = Queue::new();
        q.offer(copy("other", 5));
        for t in 0..10_000 {
            q.offer(copy("flood", 10 + t));
        }
        q.offer(copy("flood", 1)); // an older copy finishing late doesn't replace a newer one
        let got: Vec<_> = std::iter::from_fn(|| q.take_smallest())
            .map(|c| (c.project_id, c.taken_unix))
            .collect();
        assert_eq!(got, [("other".into(), 5), ("flood".into(), 10_009)]);
    }

    #[test]
    fn the_smallest_goes_first_whoever_waited_longest() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::new();
        for (project, taken, size) in [("big", 1, 900), ("small", 3, 10), ("mid", 2, 500)] {
            let tar = dir.path().join(project);
            std::fs::write(&tar, vec![0; size]).unwrap();
            q.offer(DbCopy {
                tar,
                ..copy(project, taken)
            });
        }
        let got: Vec<_> = std::iter::from_fn(|| q.take_smallest())
            .map(|c| c.project_id)
            .collect();
        assert_eq!(got, ["small", "mid", "big"]);
    }

    #[tokio::test]
    async fn an_offer_made_before_the_wait_still_wakes_it() {
        let q = Queue::new();
        q.offer(copy("p", 1));
        tokio::time::timeout(std::time::Duration::from_secs(5), q.wait())
            .await
            .expect("woken by the earlier offer");
    }
}
