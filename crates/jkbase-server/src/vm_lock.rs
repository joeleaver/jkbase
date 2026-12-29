//! One lock per VM id, held through the whole of whatever boots, stops or attaches that VM.
//!
//! LOCK ORDER, never the other way round:
//! 1. the app's VM lock, 2. that of ONE of the project's other VMs (`{id}.db`: a deploy boots it, a
//!    delete reaps it; `{id}.mail`: a delete reaps it, else [`crate::mail_vm`] has it alone), never of
//!    two at once,
//! 3. the platform lock, with all it guards, the sleeps in progress ([`crate::sleeps`]) too, 4. the
//!    routing table, then the domain map.
//!
//! A sleep holds the VM's lock (1 or 2) for as long as its snapshot takes. It is called off under the
//! platform lock alone, BEFORE queueing for the VM's: [`lock_vm`] is the only way to queue. A VM that
//! must stop is told so the same way, by whoever finds its lock taken. The sleep never waits for a VM
//! lock, so it always gets to its end, and to letting go.
//!
//! Whoever holds such another VM's lock never asks for an app's, and nobody waits for a VM lock while
//! holding the platform lock. The lock is taken once, at the outermost call: inner functions are
//! handed the [`VmGuard`]. Whoever gets it looks at the VM's state again, as it may have waited.

use crate::platform::PlatformState;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::OwnedMutexGuard;

/// The lock of the VM `id`, for whoever wants the VM or its end, queueing for at most `wait`. A sleep in
/// progress is called off first, or this would wait for its whole snapshot.
pub(crate) async fn lock_vm(
    platform: &tokio::sync::Mutex<PlatformState>,
    id: &str,
    wait: Duration,
) -> Option<VmGuard> {
    let queued = {
        let plat = platform.lock().await;
        // In one go: a sleep about to begin sees the queue ([`VmGuard::waited_for`]).
        let queued = plat.vm_locks.seat(id);
        plat.sleeps.call_off(id);
        queued
    };
    VmLocks::queue(queued, wait).await
}

type Entries = Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>;

/// The locks somebody holds or waits for. An id nobody asks for costs nothing, deleted or not.
#[derive(Clone, Default)]
pub(crate) struct VmLocks(Arc<Entries>);

/// The held lock of one VM id.
pub(crate) struct VmGuard {
    // Dropped before the seat, which then sees whether it was the last.
    _held: OwnedMutexGuard<()>,
    seat: Seat,
}

/// A holder's or waiter's share of an entry. The last to leave removes it.
struct Seat {
    entries: Arc<Entries>,
    id: String,
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
}

impl VmLocks {
    fn seat(&self, id: &str) -> (Seat, Arc<tokio::sync::Mutex<()>>) {
        let mut entries = self.0.lock().unwrap();
        let lock = entries.get(id).and_then(Weak::upgrade).unwrap_or_default();
        entries.insert(id.to_string(), Arc::downgrade(&lock));
        let seat = Seat {
            entries: self.0.clone(),
            id: id.to_string(),
            lock: Some(lock.clone()),
        };
        (seat, lock)
    }

    /// First come first served. A caller that is dropped leaves the queue.
    async fn queue(
        (seat, lock): (Seat, Arc<tokio::sync::Mutex<()>>),
        wait: Duration,
    ) -> Option<VmGuard> {
        let _held = tokio::time::timeout(wait, lock.lock_owned()).await.ok()?;
        Some(VmGuard { _held, seat })
    }

    /// Whether somebody has `id`'s lock or queues for it. Unlike [`Self::try_lock`] it takes no seat, which
    /// a sleep would see and be called off for.
    pub(crate) fn is_taken(&self, id: &str) -> bool {
        let entries = self.0.lock().unwrap();
        entries.get(id).is_some_and(|lock| lock.strong_count() > 0)
    }

    /// `id`'s lock if it is free: for loops that serve every app and may not wait for one.
    pub(crate) fn try_lock(&self, id: &str) -> Option<VmGuard> {
        let (seat, lock) = self.seat(id);
        let _held = lock.try_lock_owned().ok()?;
        Some(VmGuard { _held, seat })
    }
}

impl VmGuard {
    /// The VM id this is the lock of.
    pub(crate) fn id(&self) -> &str {
        &self.seat.id
    }

    /// Whether somebody else queues for it, or just looked whether it is free.
    pub(crate) fn waited_for(&self) -> bool {
        // The held lock and the seat have one each.
        self.seat.lock.as_ref().map_or(0, Arc::strong_count) > 2
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        // Under the map's lock, so that nobody can take a seat between the count and the removal.
        let mut entries = self.entries.lock().unwrap();
        self.lock = None;
        if entries.get(&self.id).is_some_and(|w| w.strong_count() == 0) {
            entries.remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SHORT: Duration = Duration::from_millis(20);
    const LONG: Duration = Duration::from_secs(10);

    impl VmLocks {
        pub(crate) async fn lock(&self, id: &str, wait: Duration) -> Option<VmGuard> {
            Self::queue(self.seat(id), wait).await
        }
    }

    fn entries(l: &VmLocks) -> usize {
        l.0.lock().unwrap().len()
    }

    #[tokio::test]
    async fn one_holder_per_id_and_ids_do_not_block_each_other() {
        let l = VmLocks::default();
        let a = l.lock("a", SHORT).await.unwrap();
        assert_eq!(a.id(), "a");
        assert!(l.lock("a", SHORT).await.is_none());
        assert!(l.try_lock("a").is_none());
        assert!(l.try_lock("a.db").is_some());
        drop(a);
        assert!(l.try_lock("a").is_some());
    }

    /// Whoever only looks is no one a sleep would be called off for.
    #[tokio::test]
    async fn a_look_whether_it_is_taken_is_no_seat() {
        let l = VmLocks::default();
        assert!(!l.is_taken("a"));
        assert_eq!(entries(&l), 0);
        let a = l.lock("a", SHORT).await.unwrap();
        assert!(l.is_taken("a") && !l.is_taken("a.db"));
        assert!(!a.waited_for());
        drop(a);
        assert!(!l.is_taken("a"));
    }

    /// Nothing is kept for an id once the last holder or waiter is gone, whichever leaves last.
    #[tokio::test]
    async fn an_id_nobody_uses_leaves_nothing_behind() {
        let l = VmLocks::default();
        let a = l.lock("a", SHORT).await.unwrap();
        let (l2, l3) = (l.clone(), l.clone());
        let hung_up = tokio::spawn(async move { l2.lock("a", LONG).await.is_some() });
        let next = tokio::spawn(async move { l3.lock("a", LONG).await });
        assert!(!a.waited_for());
        tokio::time::sleep(SHORT).await;
        assert!(a.waited_for());
        hung_up.abort();
        assert!(hung_up.await.is_err());
        drop(a);
        let b = next.await.unwrap().expect("the next in the queue gets it");
        assert!(l.try_lock("a").is_none(), "still the same lock");
        assert_eq!(entries(&l), 1);
        drop(b);
        assert_eq!(entries(&l), 0);
    }
}
