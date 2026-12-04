//! The fair cross-tenant admission engine shared by the host-wide build budgets
//! (`build_mem_budget` for guest RAM, `build_disk_budget` for build drives): every build VM, of
//! every tenant, reserves its units here before it boots.
//!
//! The budget is itself a cross-tenant resource, and accounts are free, so its admission policy
//! is the isolation boundary: **max-min fair across tenants, with a pinned head.**
//! - Each tenant's waiters queue FIFO. When room frees, the tenant holding the LEAST right now
//!   goes next; among equals, the tenant served longest ago (round-robin), then the one whose
//!   front waiter arrived first. A tenant with nothing running is therefore never queued behind
//!   another tenant's backlog, however many targets or projects that tenant floods in — not even
//!   behind one whose VM just exited. A fixed per-tenant share can't give that: two (free)
//!   accounts at half each still own the whole host.
//! - Once room frees but not enough for the fairest waiter, it is PINNED as the head: nothing
//!   else is admitted until it fits or gives up, even a smaller request that would fit, or a
//!   tenant that turns fairer meanwhile (re-choosing the head on every release would let tenants
//!   cycling small builds starve a big — admin-granted — VM forever). With a fixed capacity the
//!   head waits at most until the VMs already running exit: one build-VM lifetime. `max_wait`
//!   therefore only expires for a waiter queued behind OTHER waiters (or, for a capacity that
//!   moves on its own, behind whatever else is using it), and the caller's error says which.
//! - Work-conserving: with no contention, one tenant may use the whole budget.
//!
//! **Capacity** is sampled, not stored: the caller's `capacity` closure says how many units the
//! budget spans right now, held reservations included, and the room is that minus everything
//! held. Memory's is a constant; disk's is re-read from the filesystem at every admission, so
//! reservations admitted together are subtracted from one sample and can't overcommit it.
//! `None` means the capacity is unknown right now: nobody is admitted (fail closed) until a
//! later sample succeeds. Sampling runs outside the lock, at every enqueue, release and leave,
//! and every `resample_every` while anyone waits (room a capacity gains on its own is noticed).
//!
//! Work under the lock is O(tenants waiting) per admission (plus a leaving waiter's own tenant
//! queue), never O(all waiters): a tenant queueing many targets only lengthens its own queue.
//!
//! Residual (not this module's to fix): a tenant with many accounts gets one fair slot per
//! account. Per-tenant fairness is the strongest policy available without a non-free identity.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::Instant;

/// Units the budget spans right now (held included); `None` = unknown, admit nobody.
pub type CapacityFn = Box<dyn Fn() -> Option<u64> + Send + Sync>;

/// A fair host-wide budget of abstract units. Cheap to share behind an `Arc`.
pub struct FairBudget {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for FairBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FairBudget")
            .field("max_wait", &self.inner.max_wait)
            .finish_non_exhaustive()
    }
}

struct Inner {
    max_wait: Duration,
    resample_every: Option<Duration>,
    capacity: CapacityFn,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Sum of `held`. Never above the capacity sample it was last admitted against, so it can't
    /// overflow: a grant needs `units <= capacity - held_total`.
    held_total: u64,
    /// Units currently held, per tenant. A tenant holding nothing has no entry.
    held: HashMap<String, u64>,
    /// Each waiting tenant's FIFO queue. A tenant with no waiters has no entry.
    queues: HashMap<String, VecDeque<Waiter>>,
    /// The tenant whose FRONT waiter is the pinned head: chosen as fairest when room freed, but
    /// too big for what was free. Only it may be admitted until it fits or leaves.
    pinned: Option<String>,
    next_id: u64,
    /// When each tenant with holdings or waiters was last admitted (`grant_seq` order): the
    /// round-robin tie-break. Idle tenants are forgotten (they come back first, as they should).
    last_grant: HashMap<String, u64>,
    grant_seq: u64,
}

struct Waiter {
    id: u64,
    units: u64,
    grant: oneshot::Sender<Reservation>,
}

/// One build VM's hold on a budget; dropping it returns the units and admits whoever is next.
pub struct Reservation {
    budget: Arc<Inner>,
    tenant: String,
    units: u64,
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation")
            .field("tenant", &self.tenant)
            .field("units", &self.units)
            .finish()
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        {
            let mut st = self.budget.lock();
            st.held_total -= self.units;
            if let Some(h) = st.held.get_mut(&self.tenant) {
                *h -= self.units;
                if *h == 0 {
                    st.held.remove(&self.tenant);
                }
            }
        }
        redispatch(&self.budget);
    }
}

/// Why a reservation attempt gave up: it waited `max_wait` without being admitted.
#[derive(Debug)]
pub struct WaitedOut {
    pub waited: Duration,
    /// Units the same tenant held when it gave up: non-zero means its own builds were in the way.
    pub own_held: u64,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // The state is only ever mutated by complete, panic-free critical sections.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// The tenant to serve next: the pinned one if any, else the one holding least, then served
/// longest ago, then whose front waiter arrived first. O(tenants waiting).
fn next_tenant(st: &State) -> Option<String> {
    if let Some(t) = &st.pinned {
        return Some(t.clone());
    }
    st.queues
        .iter()
        .filter_map(|(t, q)| q.front().map(|w| (t, w.id)))
        .min_by_key(|(t, front_id)| {
            let held = st.held.get(*t).copied().unwrap_or(0);
            let last = st.last_grant.get(*t).copied().unwrap_or(0);
            (held, last, *front_id)
        })
        .map(|(t, _)| t.clone())
}

/// Sample the capacity (outside the lock: it may touch the filesystem), then admit whoever now
/// fits. Grants whose waiter is already gone are dropped here, after unlocking (their own drop
/// re-locks and dispatches again).
fn redispatch(budget: &Arc<Inner>) {
    let capacity = (budget.capacity)();
    let undelivered = {
        let mut st = budget.lock();
        dispatch(budget, &mut st, capacity)
    };
    drop(undelivered);
}

/// Admit waiters while the next one fits in `capacity - held`; pin it as the head when it
/// doesn't. An unknown capacity admits nobody and leaves the pin as it is.
fn dispatch(budget: &Arc<Inner>, st: &mut State, capacity: Option<u64>) -> Vec<Reservation> {
    let mut undelivered = Vec::new();
    let Some(capacity) = capacity else {
        return undelivered;
    };
    while let Some(tenant) = next_tenant(st) {
        let room = capacity.saturating_sub(st.held_total);
        let queue = st.queues.get_mut(&tenant).expect("next_tenant has a queue");
        let units = queue.front().expect("queues are never left empty").units;
        if units > room {
            // Room is now accumulating for this waiter: pin it, so nobody takes that room past
            // it until it fits or leaves. With NO room there is nothing to protect, and pinning
            // would keep a tenant arriving fairer (nothing running) behind it.
            if room > 0 {
                st.pinned = Some(tenant);
            }
            break;
        }
        let w = queue.pop_front().expect("checked above");
        if queue.is_empty() {
            st.queues.remove(&tenant);
        }
        st.pinned = None;
        st.held_total += units;
        *st.held.entry(tenant.clone()).or_default() += units;
        st.grant_seq += 1;
        let seq = st.grant_seq;
        st.last_grant.insert(tenant.clone(), seq);
        let r = Reservation {
            budget: budget.clone(),
            tenant,
            units,
        };
        if let Err(r) = w.grant.send(r) {
            undelivered.push(r);
        }
    }
    let State {
        held,
        queues,
        last_grant,
        ..
    } = st;
    last_grant.retain(|t, _| held.contains_key(t) || queues.contains_key(t));
    undelivered
}

/// Removes a cancelled (dropped) or timed-out reservation attempt from the queue, so a waiter
/// that gave up never blocks the head.
struct QueueSlot<'a> {
    budget: &'a Arc<Inner>,
    tenant: String,
    id: u64,
}

impl QueueSlot<'_> {
    /// Leave the queue. True if this waiter was still queued (not yet granted).
    fn leave(&self) -> bool {
        {
            let mut st = self.budget.lock();
            let Some(queue) = st.queues.get_mut(&self.tenant) else {
                return false;
            };
            let Some(pos) = queue.iter().position(|w| w.id == self.id) else {
                return false;
            };
            queue.remove(pos);
            if queue.is_empty() {
                st.queues.remove(&self.tenant);
            }
            // The pinned head is its tenant's FRONT waiter; if that was us, unpin.
            if pos == 0 && st.pinned.as_deref() == Some(self.tenant.as_str()) {
                st.pinned = None;
            }
        }
        // Removing the head may let the next waiter in.
        redispatch(self.budget);
        true
    }
}

impl Drop for QueueSlot<'_> {
    fn drop(&mut self) {
        self.leave();
    }
}

impl FairBudget {
    pub fn new(max_wait: Duration, resample_every: Option<Duration>, capacity: CapacityFn) -> Self {
        Self {
            inner: Arc::new(Inner {
                max_wait,
                resample_every,
                capacity,
                state: Mutex::new(State::default()),
            }),
        }
    }

    /// Units held by every reservation right now.
    pub fn held_total(&self) -> u64 {
        self.inner.lock().held_total
    }

    /// Reserve `units` for one build VM of `tenant`, waiting (up to `max_wait`) for its fair
    /// turn. The caller refuses a request that could never fit BEFORE calling this: here it
    /// would only wait out `max_wait`.
    pub async fn reserve(&self, tenant: &str, units: u64) -> Result<Reservation, WaitedOut> {
        let (tx, mut rx) = oneshot::channel();
        let slot = {
            let mut st = self.inner.lock();
            let id = st.next_id;
            st.next_id += 1;
            st.queues
                .entry(tenant.to_string())
                .or_default()
                .push_back(Waiter {
                    id,
                    units,
                    grant: tx,
                });
            QueueSlot {
                budget: &self.inner,
                tenant: tenant.to_string(),
                id,
            }
        };
        redispatch(&self.inner);
        // Cancel-safe: if this future is dropped mid-wait, `slot` leaves the queue, and a grant
        // already sitting in the channel is dropped with `rx`, returning its units.
        let wait = self.inner.max_wait;
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let step = self.inner.resample_every.map_or(left, |t| t.min(left));
            match tokio::time::timeout(step, &mut rx).await {
                Ok(Ok(r)) => return Ok(r),
                Ok(Err(_)) => unreachable!("the sender lives in the queue until it is sent"),
                Err(_) if Instant::now() < deadline => redispatch(&self.inner),
                Err(_) => break,
            }
        }
        if !slot.leave() {
            // Granted between the deadline and leaving the queue: take it.
            if let Ok(r) = rx.try_recv() {
                return Ok(r);
            }
        }
        let own_held = self.inner.lock().held.get(tenant).copied().unwrap_or(0);
        Err(WaitedOut {
            waited: wait,
            own_held,
        })
    }

    /// Waiters queued right now, all tenants.
    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.inner.lock().queues.values().map(VecDeque::len).sum()
    }

    /// Tenants holding anything right now.
    #[cfg(test)]
    pub fn holders(&self) -> usize {
        self.inner.lock().held.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A capacity the test moves by hand; `u64::MAX` stands for "unknown" (`None`).
    fn movable(start: u64) -> (Arc<AtomicU64>, CapacityFn) {
        let cap = Arc::new(AtomicU64::new(start));
        let c = cap.clone();
        let f: CapacityFn = Box::new(move || match c.load(Ordering::SeqCst) {
            u64::MAX => None,
            n => Some(n),
        });
        (cap, f)
    }

    async fn not_admitted(b: &FairBudget, tenant: &str, units: u64) -> bool {
        tokio::time::timeout(Duration::from_millis(50), b.reserve(tenant, units))
            .await
            .is_err()
    }

    #[tokio::test]
    async fn holdings_are_subtracted_from_each_fresh_sample() {
        let (cap, f) = movable(100);
        let b = FairBudget::new(Duration::from_secs(5), None, f);
        let a = b.reserve("t1", 60).await.unwrap();
        assert!(not_admitted(&b, "t2", 60).await, "100 - 60 held leaves 40");
        let c = b.reserve("t2", 40).await.unwrap();
        assert_eq!(b.held_total(), 100);
        // The capacity shrinks under the holders (something else filled the disk): nothing new
        // fits, and the arithmetic saturates rather than wrapping.
        cap.store(50, Ordering::SeqCst);
        assert!(not_admitted(&b, "t3", 1).await);
        drop((a, c));
        assert_eq!((b.held_total(), b.holders(), b.queued()), (0, 0, 0));
        b.reserve("t3", 50)
            .await
            .expect("released units are reusable");
    }

    #[tokio::test]
    async fn an_unknown_capacity_admits_nobody_until_a_sample_succeeds() {
        let (cap, f) = movable(u64::MAX);
        let b = Arc::new(FairBudget::new(
            Duration::from_secs(5),
            Some(Duration::from_millis(10)),
            f,
        ));
        assert!(not_admitted(&b, "t1", 1).await, "fail closed");
        let w = {
            let b = b.clone();
            tokio::spawn(async move { b.reserve("t1", 10).await })
        };
        while b.queued() < 1 {
            tokio::task::yield_now().await;
        }
        cap.store(10, Ordering::SeqCst);
        let r = tokio::time::timeout(Duration::from_secs(1), w)
            .await
            .expect("the periodic resample admits it once the capacity is known")
            .unwrap()
            .unwrap();
        drop(r);
    }

    #[tokio::test]
    async fn room_gained_on_its_own_is_noticed_while_waiting() {
        let (cap, f) = movable(10);
        let b = Arc::new(FairBudget::new(
            Duration::from_secs(5),
            Some(Duration::from_millis(10)),
            f,
        ));
        let w = {
            let b = b.clone();
            tokio::spawn(async move { b.reserve("t1", 20).await })
        };
        while b.queued() < 1 {
            tokio::task::yield_now().await;
        }
        cap.store(20, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(1), w)
            .await
            .expect("admitted without any release")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn timing_out_reports_the_tenants_own_holdings_and_leaves_the_queue() {
        let (_cap, f) = movable(10);
        let b = FairBudget::new(
            Duration::from_millis(30),
            Some(Duration::from_millis(10)),
            f,
        );
        let held = b.reserve("t1", 10).await.unwrap();
        let e = b.reserve("t1", 5).await.unwrap_err();
        assert_eq!(e.own_held, 10);
        let e = b.reserve("t2", 5).await.unwrap_err();
        assert_eq!(e.own_held, 0);
        assert_eq!(b.queued(), 0);
        drop(held);
        b.reserve("t2", 10)
            .await
            .expect("budget intact after timeouts");
    }

    #[tokio::test]
    async fn a_pinned_head_holds_its_room_against_a_smaller_later_request() {
        let (_cap, f) = movable(100);
        let b = Arc::new(FairBudget::new(Duration::from_secs(5), None, f));
        let held = b.reserve("busy", 60).await.unwrap();
        let big = {
            let b = b.clone();
            tokio::spawn(async move { b.reserve("big", 80).await })
        };
        while b.queued() < 1 {
            tokio::task::yield_now().await;
        }
        assert!(
            not_admitted(&b, "small", 10).await,
            "40 free, but pinned for `big`"
        );
        drop(held);
        let r = tokio::time::timeout(Duration::from_secs(1), big)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(r);
    }
}
