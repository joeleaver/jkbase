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

    /// Take everything queued, oldest data first (so a round is fair to whoever waited longest).
    pub(crate) fn drain(&self) -> Vec<DbCopy> {
        let mut jobs: Vec<DbCopy> = self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .map(|(_, c)| c)
            .collect();
        jobs.sort_by_key(|c| c.taken_unix);
        jobs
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
        let jobs = q.drain();
        let got: Vec<_> = jobs
            .iter()
            .map(|c| (c.project_id.as_str(), c.taken_unix))
            .collect();
        assert_eq!(got, [("other", 5), ("flood", 10_009)]);
        assert!(q.drain().is_empty());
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
