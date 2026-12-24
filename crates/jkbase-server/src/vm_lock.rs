//! One lock per VM id, held through the whole of whatever boots, stops or attaches that VM.
//!
//! LOCK ORDER, never the other way round:
//! 1. the app's VM lock, 2. that of ONE of the project's other VMs (`{id}.db`: a deploy boots it, a
//!    delete reaps it), never of two at once,
//! 3. the platform lock, 4. the routing table, then the domain map.
//!
//! Whoever holds such another VM's lock never asks for an app's, and nobody waits for a VM lock while holding
//! the platform lock. The lock is taken once, at the outermost call: inner functions are handed the
//! [`VmGuard`]. Whoever gets it looks at the VM's state again, as it may have waited.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::OwnedMutexGuard;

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

    /// Queue for `id`'s lock, first come first served, for at most `wait`. A caller that is dropped
    /// leaves the queue.
    pub(crate) async fn lock(&self, id: &str, wait: Duration) -> Option<VmGuard> {
        let (seat, lock) = self.seat(id);
        let _held = tokio::time::timeout(wait, lock.lock_owned()).await.ok()?;
        Some(VmGuard { _held, seat })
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

    /// Nothing is kept for an id once the last holder or waiter is gone, whichever leaves last.
    #[tokio::test]
    async fn an_id_nobody_uses_leaves_nothing_behind() {
        let l = VmLocks::default();
        let a = l.lock("a", SHORT).await.unwrap();
        let (l2, l3) = (l.clone(), l.clone());
        let hung_up = tokio::spawn(async move { l2.lock("a", LONG).await.is_some() });
        let next = tokio::spawn(async move { l3.lock("a", LONG).await });
        tokio::time::sleep(SHORT).await;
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
