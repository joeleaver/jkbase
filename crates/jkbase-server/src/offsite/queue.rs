//! Database copies waiting for the off-host job: **one slot per project, newest wins**.
//!
//! On-demand backups are unlimited, so a bounded FIFO that drops on full lets one tenant keep it
//! full and starve everyone else's nightly copies. Keyed by project, a tenant flooding offers
//! only replaces its own pending copy; every other project's stays queued for the next round.
//! The map is bounded by the number of projects, and the per-tenant daily cap
//! (`Store::may_send_backup_copy`) still decides what is actually sent.
//!
//! **The smallest tar first, but none for ever** ([`AGED`]): small ones offered all day would
//! otherwise keep a large one waiting for good. What waited too long goes before all others, by
//! when it last had a turn or, if it never did, when its slot was first filled. So:
//! - a newer copy in the slot doesn't start the wait again, nor does offering often shorten it;
//! - a copy that failed has waited since it first did, but its next goes behind those that were
//!   waiting when it was tried: one failing every time can't keep the lane;
//! - one sent, or not owed today, starts afresh, and so does a database made anew: dropping and
//!   making one again while it is sent, to have it fail, earns nothing.
//!
//! Waits are on the monotonic clock: setting the server's changes none. A restart forgets them
//! with the queue.

use super::worker::DbCopy;
use jkbase_pace::priority::Normal;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// Waiting this long, a copy goes before every smaller one. Long enough that the small ones, most
/// of them, go ahead of the night's large ones; short enough that with the largest usual copy
/// already on its way (20 GB: up to 10 hours, [`super::lanes`]) a nightly begins within a day of
/// its offer. When many have waited this long there is more to send than the lane can: all are late
/// then, in turn, and none is left out.
const AGED: Duration = Duration::from_secs(12 * 60 * 60);
/// How long a failed copy's wait is remembered with no new copy offered: past the next nightly.
const REMEMBERED: Duration = Duration::from_secs(48 * 60 * 60);

/// A project's place: a copy waiting, one taken and not known to be sent, or both.
struct Slot {
    /// The project's generation and its database's incarnation: another's wait isn't inherited.
    of: (String, String),
    copy: Option<DbCopy>,
    /// When `copy`'s place was first filled.
    filled: Instant,
    unsent: Option<Unsent>,
}

/// A copy taken and not sent, or not yet.
#[derive(Clone, Copy)]
struct Unsent {
    /// Since when it waited.
    since: Instant,
    taken: Instant,
}

impl Slot {
    fn since(&self) -> Instant {
        self.unsent.map_or(self.filled, |u| u.since)
    }

    /// Its place among those that waited too long: the earliest goes first.
    fn turn(&self) -> Instant {
        self.unsent.map_or(self.filled, |u| u.taken)
    }
}

#[derive(Default)]
pub(crate) struct Queue {
    slots: Mutex<HashMap<String, Slot>>,
    wake: Notify,
}

impl Queue {
    pub(crate) fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Queue `copy` in its project's slot, replacing an older one there. Never blocks.
    pub(crate) fn offer(&self, copy: DbCopy) {
        {
            let now = Instant::now();
            let of = (copy.generation.clone(), copy.db_incarnation.clone());
            let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            match slots.get_mut(&copy.project_id) {
                Some(Slot { copy: Some(c), .. }) if c.taken_unix > copy.taken_unix => return,
                Some(slot) if slot.of == of => {
                    if slot.copy.is_none() {
                        slot.filled = now;
                    }
                    slot.copy = Some(copy);
                }
                _ => {
                    let slot = Slot {
                        of,
                        filled: now,
                        unsent: None,
                        copy: Some(copy.clone()),
                    };
                    slots.insert(copy.project_id, slot);
                }
            }
        }
        self.wake.notify_one();
    }

    /// Take the next copy to send (module docs): under the read limit a large one takes hours, which
    /// the others needn't wait, up to a point. Among equals the oldest data goes first. One whose
    /// tar is gone counts as empty: it ends at once. [`Queue::settled`] ends its wait; without it,
    /// it failed.
    pub(crate) fn take_next(&self) -> Option<DbCopy> {
        let now = Instant::now();
        // The sizes are asked of the disk under the lock, which `offer` waits for on a runtime that
        // serves tenants.
        let _normal = Normal::enter();
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        slots.retain(|_, s| {
            s.copy.is_some() || s.unsent.is_some_and(|u| now - u.taken < REMEMBERED)
        });
        let aged = slots
            .values_mut()
            .filter(|s| s.copy.is_some() && now - s.since() >= AGED)
            .min_by_key(|s| s.turn());
        let slot = match aged {
            Some(slot) => slot,
            None => slots.values_mut().min_by_key(|s| match &s.copy {
                Some(c) => {
                    let size = std::fs::metadata(&c.tar).map_or(0, |m| m.len());
                    (false, size, c.taken_unix)
                }
                None => (true, 0, 0),
            })?,
        };
        let copy = slot.copy.take()?;
        slot.unsent = Some(Unsent {
            since: slot.since(),
            taken: now,
        });
        Some(copy)
    }

    /// `copy`, taken before, was sent or isn't owed: its project's next one waits from its own
    /// offer.
    pub(crate) fn settled(&self, copy: &DbCopy) {
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(slot) = slots.get_mut(&copy.project_id)
            && slot.of.0 == copy.generation
            && slot.of.1 == copy.db_incarnation
        {
            slot.unsent = None;
            if slot.copy.is_none() {
                slots.remove(&copy.project_id);
            }
        }
    }

    /// Whether `project` has a copy waiting, or one taken and not settled.
    #[cfg(test)]
    pub(super) fn remembers(&self, project: &str) -> bool {
        self.slots.lock().unwrap().contains_key(project)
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
        let got: Vec<_> = std::iter::from_fn(|| q.take_next())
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
        let got: Vec<_> = std::iter::from_fn(|| q.take_next())
            .map(|c| c.project_id)
            .collect();
        assert_eq!(got, ["small", "mid", "big"]);
    }

    #[test]
    fn a_lane_waits_for_the_slots_at_normal_priority() {
        let q = Queue::new();
        let theirs = q.clone();
        let held = q.slots.lock().unwrap();
        let take = move || assert!(theirs.take_next().is_none());
        assert!(jkbase_pace::priority::watch::waits_at_normal(held, take));
    }

    /// Offers `project`'s copy of `size` bytes, taken at `taken_unix`.
    fn offer(q: &Queue, dir: &tempfile::TempDir, project: &str, taken_unix: u64, size: usize) {
        let tar = dir.path().join(format!("{project}-{taken_unix}"));
        std::fs::write(&tar, vec![0; size]).unwrap();
        q.offer(DbCopy {
            tar,
            ..copy(project, taken_unix)
        });
    }

    /// Takes the next copy and settles it: whose it was.
    fn send(q: &Queue) -> Option<String> {
        let c = q.take_next()?;
        q.settled(&c);
        Some(c.project_id)
    }

    const HOUR: Duration = Duration::from_secs(3600);

    /// Small ones always waiting, and a large one offered anew each hour: it goes once it has waited
    /// long enough, its newest copy, and only once: the wait isn't inherited after a send.
    #[tokio::test(start_paused = true)]
    async fn a_large_copy_goes_though_smaller_ones_keep_coming() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::new();
        let mut went = Vec::new();
        offer(&q, &dir, "big", 0, 900);
        tokio::time::advance(Duration::from_secs(60)).await;
        for hour in 0..30 {
            offer(&q, &dir, "big", hour, 900);
            offer(&q, &dir, "s1", hour, 10);
            offer(&q, &dir, "s2", hour, 20);
            let c = q.take_next().unwrap();
            if c.project_id == "big" {
                went.push((hour, c.taken_unix));
            }
            q.settled(&c);
            tokio::time::advance(HOUR).await;
        }
        // Offered again at 13, it waits its 12 hours from then.
        assert_eq!(went, [(12, 12), (25, 25)]);
    }

    /// Those that waited too long go by how long, not by size.
    #[tokio::test(start_paused = true)]
    async fn the_longest_waiting_goes_first_among_those_that_waited_too_long() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::new();
        for (n, (project, size)) in [("big", 900), ("mid", 500), ("small", 10)]
            .into_iter()
            .enumerate()
        {
            offer(&q, &dir, project, n as u64, size);
            tokio::time::advance(HOUR).await;
        }
        offer(&q, &dir, "big", 9, 900); // a newer one keeps the place
        tokio::time::advance(AGED - HOUR).await;
        offer(&q, &dir, "new", 10, 1);
        let went: Vec<_> = std::iter::from_fn(|| send(&q)).collect();
        assert_eq!(went, ["big", "mid", "small", "new"]);
    }

    /// A failed copy's next has waited since the first, but not ahead of those waiting when it
    /// was tried; after one is sent nothing of it is left.
    #[tokio::test(start_paused = true)]
    async fn a_failed_copy_keeps_its_wait_but_not_the_lane() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::new();
        offer(&q, &dir, "fails", 0, 900);
        assert_eq!(q.take_next().unwrap().project_id, "fails");
        tokio::time::advance(Duration::from_secs(60)).await;
        offer(&q, &dir, "other", 1, 500);
        tokio::time::advance(AGED).await;
        offer(&q, &dir, "fails", 2, 900);
        offer(&q, &dir, "small", 2, 10);
        assert_eq!(q.take_next().unwrap().project_id, "fails", "before small");
        offer(&q, &dir, "fails", 3, 900);
        assert_eq!(send(&q).unwrap(), "other", "waiting when it was tried");
        assert_eq!(send(&q).unwrap(), "fails");
        offer(&q, &dir, "fails", 4, 900);
        assert_eq!(send(&q).unwrap(), "small", "sent, so it starts afresh");
    }

    /// Offered while the one before it is sent, a copy waits from its own offer; a database made
    /// anew inherits no wait, nor does settling the old one's copy touch it.
    #[tokio::test(start_paused = true)]
    async fn a_wait_is_one_copys_and_one_databases() {
        let dir = tempfile::tempdir().unwrap();
        let q = Queue::new();
        offer(&q, &dir, "p", 0, 900);
        tokio::time::advance(AGED).await;
        let first = q.take_next().unwrap();
        offer(&q, &dir, "p", 1, 900);
        q.settled(&first);
        offer(&q, &dir, "small", 1, 10);
        assert_eq!(send(&q).unwrap(), "small");

        tokio::time::advance(AGED).await;
        let old = q.take_next().unwrap();
        q.offer(DbCopy {
            db_incarnation: "made anew".into(),
            ..copy("p", 2)
        });
        q.settled(&old);
        offer(&q, &dir, "q", 0, 0); // older data, so first if neither has waited long
        assert_eq!(send(&q).unwrap(), "q");
        assert_eq!(send(&q).unwrap(), "p");
        assert!(q.slots.lock().unwrap().is_empty());
    }

    /// A project whose copy failed and that never offers another is forgotten.
    #[tokio::test(start_paused = true)]
    async fn a_failed_copy_is_not_remembered_for_ever() {
        let q = Queue::new();
        q.offer(copy("p", 1));
        q.take_next().unwrap();
        tokio::time::advance(REMEMBERED).await;
        assert!(q.take_next().is_none());
        assert!(q.slots.lock().unwrap().is_empty());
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
