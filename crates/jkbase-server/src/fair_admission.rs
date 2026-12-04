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
//! **Capacity** ([`Capacity`]) is either fixed (memory) or sampled (disk). A sampled capacity
//! is re-read at every enqueue, release and leave, and every `every` while anyone waits (room
//! it gains on its own is noticed); the room is the sample minus everything held, so
//! reservations admitted together can't overcommit one sample. `None` means the capacity is
//! unknown right now: nobody is admitted (fail closed) until a later sample succeeds. Sampling
//! touches the filesystem, so it runs on the blocking pool, never under the lock, on a runtime
//! thread, or inside a `Drop`. And because a sampled capacity can SHRINK, a waiter that no
//! longer fits even with every reservation returned is refused ([`Denied::NeverFits`]) rather
//! than left pinned as the head, stalling everyone behind it — but only once the misfit has
//! PERSISTED for a whole re-sample interval (`every`): free space also dips for a moment (a
//! capture copy, a snapshot being written), and refusing on one low sample would fail a build
//! that a few seconds later fits.
//!
//! **Groups and growth** ([`Ask`]). A build job's own files grow by admission while the job
//! runs, and are released only when it ends. So for a request from inside a job (its build VM,
//! or the job's own growth), the job's holdings are STUCK: they can't come back while that
//! request waits, and the "can it ever fit" test leaves them out of what could be freed. And a
//! job's growth ([`Ask::Grow`]) is served before every tenant queue, pinned head included, in
//! FIFO order: the job's other holders (its build VMs mid-collection) may be waiting on that
//! growth to finish, so queueing it behind a head that waits for THEIR release would stall both
//! until `max_wait`. What growth can take ahead of the head is bounded by the growing jobs'
//! limits; a job's VMs still queue fairly.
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

#[path = "fair_admission_ask.rs"]
mod ask;
pub use ask::{Ask, Group};

/// Units the budget spans right now; `None` = unknown, admit nobody.
pub type CapacityFn = Box<dyn Fn() -> Option<u64> + Send + Sync>;

/// Whether `units` can never be admitted under a sampled `capacity`, with `returnable` units
/// out that may come back while it waits and `stuck` units out that can't (its own group's):
/// `(units, capacity, returnable, stuck) -> bool`.
pub type NeverFitsFn = fn(u64, u64, u64, u64) -> bool;

/// How many units a budget spans.
pub enum Capacity {
    /// A constant total, freed only by releases (memory). Dispatch runs inline; nothing is
    /// re-sampled, and a request bigger than the total is the caller's to refuse up front.
    Fixed(u64),
    /// A capacity that moves on its own (disk free space).
    Sampled {
        /// Reads the capacity; may block on the filesystem.
        sample: CapacityFn,
        /// How often a waiter re-samples.
        every: Duration,
        /// Refuses a waiter at dispatch once it can no longer fit.
        never_fits: NeverFitsFn,
    },
}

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
    capacity: Capacity,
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
    /// Growth waiters ([`Ask::Grow`]), FIFO, served before every tenant queue.
    growth: VecDeque<Waiter>,
    /// Units held per group, for groups holding anything.
    group_held: HashMap<Group, u64>,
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
    tenant: String,
    units: u64,
    ask: Ask,
    grant: oneshot::Sender<Grant>,
    /// When dispatch first found this waiter unable to EVER fit, while it still can't; cleared
    /// by any dispatch that finds it might fit again.
    misfit_since: Option<Instant>,
}

/// What dispatch tells a waiter.
enum Grant {
    Admitted(Reservation),
    /// The (sampled) capacity shrank below anything this waiter could ever get.
    NeverFits,
}

/// One build VM's hold on a budget; dropping it returns the units and admits whoever is next.
pub struct Reservation {
    budget: Arc<Inner>,
    tenant: String,
    units: u64,
    /// The group these units count toward, if any.
    group: Option<Group>,
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation")
            .field("tenant", &self.tenant)
            .field("units", &self.units)
            .finish()
    }
}

impl Reservation {
    /// Units this reservation holds.
    pub fn units(&self) -> u64 {
        self.units
    }

    /// Split `units` (at most all of them) off into a reservation of its own, for the same
    /// tenant, that is released on its own: the totals held don't change, so nobody is
    /// admitted by a split. For a hold whose parts end at different times.
    pub fn split_off(&mut self, units: u64) -> Reservation {
        let units = units.min(self.units);
        self.units -= units;
        Reservation {
            budget: self.budget.clone(),
            tenant: self.tenant.clone(),
            units,
            group: self.group,
        }
    }

    /// Count these units toward `group` from now on (a job taking over what its build VM
    /// wrote). Admits nobody: a waiter can only fit less.
    pub fn join(&mut self, group: Group) {
        if self.group == Some(group) {
            return;
        }
        let mut st = self.budget.lock();
        if let Some(old) = self.group {
            st.release_group(old, self.units);
        }
        if self.units > 0 {
            *st.group_held.entry(group).or_default() += self.units;
        }
        self.group = Some(group);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.units == 0 {
            return;
        }
        {
            let mut st = self.budget.lock();
            st.held_total -= self.units;
            if let Some(h) = st.held.get_mut(&self.tenant) {
                *h -= self.units;
                if *h == 0 {
                    st.held.remove(&self.tenant);
                }
            }
            if let Some(g) = self.group {
                st.release_group(g, self.units);
            }
        }
        // Never samples here: a sampled capacity is read on the blocking pool.
        redispatch(&self.budget);
    }
}

/// Why a reservation attempt was not admitted.
#[derive(Debug)]
pub enum Denied {
    /// It waited `max_wait` without being admitted.
    WaitedOut(WaitedOut),
    /// The sampled capacity shrank until this request could never fit, even with every
    /// reservation returned.
    NeverFits,
}

/// A wait that ran out.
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

impl State {
    fn release_group(&mut self, group: Group, units: u64) {
        if let Some(h) = self.group_held.get_mut(&group) {
            *h -= units;
            if *h == 0 {
                self.group_held.remove(&group);
            }
        }
    }

    /// What is held, split into `(returnable, stuck)` for a request asking as `ask`.
    fn held_split(&self, ask: Ask) -> (u64, u64) {
        let stuck = ask
            .group()
            .and_then(|g| self.group_held.get(&g))
            .copied()
            .unwrap_or(0);
        (self.held_total - stuck, stuck)
    }

    /// The queue dispatch serves next: the growth queue (`None`) or a tenant's.
    fn queue_mut(&mut self, from: Option<&str>) -> &mut VecDeque<Waiter> {
        match from {
            None => &mut self.growth,
            Some(t) => self.queues.get_mut(t).expect("next_tenant has a queue"),
        }
    }

    /// Take the front waiter of `from`'s queue, dropping a tenant queue it empties.
    fn pop_front(&mut self, from: Option<&str>) -> Waiter {
        let w = self
            .queue_mut(from)
            .pop_front()
            .expect("queues are never left empty");
        if let Some(t) = from
            && self.queues.get(t).is_some_and(VecDeque::is_empty)
        {
            self.queues.remove(t);
        }
        w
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

/// Re-dispatch without blocking the caller's thread: a fixed capacity dispatches inline (no
/// I/O); a sampled one is sampled and dispatched on the blocking pool when a runtime is
/// running (a `Drop` or a waiter's tick never stats the filesystem on a runtime thread), and
/// inline otherwise (no runtime: this thread may block).
fn redispatch(budget: &Arc<Inner>) {
    if matches!(budget.capacity, Capacity::Sampled { .. })
        && let Ok(rt) = tokio::runtime::Handle::try_current()
    {
        let b = budget.clone();
        drop(rt.spawn_blocking(move || redispatch_now(&b)));
        return;
    }
    redispatch_now(budget);
}

/// [`redispatch`], waiting for it (a sampled capacity still samples on the blocking pool).
async fn redispatch_settled(budget: &Arc<Inner>) {
    if matches!(budget.capacity, Capacity::Sampled { .. }) {
        let b = budget.clone();
        // A panicking sampler fails only this pass; the next sample retries.
        let _ = tokio::task::spawn_blocking(move || redispatch_now(&b)).await;
    } else {
        redispatch_now(budget);
    }
}

/// Sample the capacity (outside the lock), then admit whoever now fits. Grants whose waiter is
/// already gone are dropped here, after unlocking (their own drop re-locks and dispatches).
fn redispatch_now(budget: &Arc<Inner>) {
    let (capacity, never_fits) = match &budget.capacity {
        Capacity::Fixed(total) => (Some(*total), None),
        Capacity::Sampled {
            sample,
            never_fits,
            every,
        } => (sample(), Some((*never_fits, *every))),
    };
    let undelivered = {
        let mut st = budget.lock();
        dispatch(budget, &mut st, capacity, never_fits)
    };
    drop(undelivered);
}

/// Admit waiters while the next one fits in `capacity - held`: growth first (FIFO), then the
/// tenant queues. A tenant's waiter that doesn't fit is pinned as the head; a growth waiter
/// that doesn't fit holds everyone back the same way. With `never_fits`, a next waiter that
/// has been unable to fit at all for at least the re-sample interval (its own group's holdings
/// counted as staying) is refused and unpinned instead, and dispatch goes on to the one after
/// it. An unknown capacity admits nobody and leaves the pin as it is.
fn dispatch(
    budget: &Arc<Inner>,
    st: &mut State,
    capacity: Option<u64>,
    never_fits: Option<(NeverFitsFn, Duration)>,
) -> Vec<Reservation> {
    let mut undelivered = Vec::new();
    let Some(capacity) = capacity else {
        return undelivered;
    };
    let now = Instant::now();
    loop {
        // `None` = the growth queue.
        let from = if st.growth.is_empty() {
            match next_tenant(st) {
                Some(t) => Some(t),
                None => break,
            }
        } else {
            None
        };
        let from = from.as_deref();
        let room = capacity.saturating_sub(st.held_total);
        let (units, ask) = {
            let w = st
                .queue_mut(from)
                .front()
                .expect("queues are never left empty");
            (w.units, w.ask)
        };
        let (returnable, stuck) = st.held_split(ask);
        let misfit =
            units > room && never_fits.is_some_and(|(f, _)| f(units, capacity, returnable, stuck));
        let front = st.queue_mut(from).front_mut().expect("checked above");
        let since = if misfit {
            *front.misfit_since.get_or_insert(now)
        } else {
            front.misfit_since = None;
            now
        };
        if misfit && never_fits.is_some_and(|(_, every)| now.duration_since(since) >= every) {
            // The capacity moved since it queued, and has stayed too small for a whole
            // re-sample interval: pinned or not, it would only hold everyone else up until
            // `max_wait`, then fail anyway.
            let w = st.pop_front(from);
            if from.is_some() && st.pinned.as_deref() == from {
                st.pinned = None;
            }
            let _ = w.grant.send(Grant::NeverFits);
            continue;
        }
        if units > room {
            // Room is now accumulating for this waiter: pin it, so nobody takes that room past
            // it until it fits or leaves. With NO room there is nothing to protect, and pinning
            // would keep a tenant arriving fairer (nothing running) behind it. (Growth needs no
            // pin: it is always served first.)
            if let Some(t) = from
                && room > 0
            {
                st.pinned = Some(t.to_string());
            }
            break;
        }
        let w = st.pop_front(from);
        if from.is_some() {
            // A tenant's grant was the pinned head, or there was none. (Growth served ahead of
            // a pinned head leaves it pinned.)
            st.pinned = None;
        }
        let group = w.ask.joins();
        st.held_total += units;
        *st.held.entry(w.tenant.clone()).or_default() += units;
        if let Some(g) = group {
            *st.group_held.entry(g).or_default() += units;
        }
        st.grant_seq += 1;
        let seq = st.grant_seq;
        st.last_grant.insert(w.tenant.clone(), seq);
        let r = Reservation {
            budget: budget.clone(),
            tenant: w.tenant,
            units,
            group,
        };
        if let Err(Grant::Admitted(r)) = w.grant.send(Grant::Admitted(r)) {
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
    /// Queued as growth (`Ask::Grow`) rather than in its tenant's queue.
    growth: bool,
}

impl QueueSlot<'_> {
    /// Leave the queue. True if this waiter was still queued (not yet granted).
    fn leave(&self) -> bool {
        {
            let mut st = self.budget.lock();
            if self.growth {
                let Some(pos) = st.growth.iter().position(|w| w.id == self.id) else {
                    return false;
                };
                st.growth.remove(pos);
            } else {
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
    pub fn new(max_wait: Duration, capacity: Capacity) -> Self {
        Self {
            inner: Arc::new(Inner {
                max_wait,
                capacity,
                state: Mutex::new(State::default()),
            }),
        }
    }

    /// Units held by every reservation right now.
    #[cfg(test)]
    pub fn held_total(&self) -> u64 {
        self.inner.lock().held_total
    }

    /// What is held right now, split into `(returnable, stuck)` for a request asking as `ask`.
    pub fn held_split(&self, ask: Ask) -> (u64, u64) {
        self.inner.lock().held_split(ask)
    }

    /// Reserve `units` for one build VM of `tenant`, waiting (up to `max_wait`) for its fair
    /// turn. The caller refuses a request that could never fit BEFORE calling this: here it
    /// would only wait out `max_wait`.
    pub async fn reserve(&self, tenant: &str, units: u64) -> Result<Reservation, Denied> {
        self.reserve_as(tenant, units, Ask::Plain).await
    }

    /// [`Self::reserve`], for a request related to a group as `ask` says (module docs).
    pub async fn reserve_as(
        &self,
        tenant: &str,
        units: u64,
        ask: Ask,
    ) -> Result<Reservation, Denied> {
        let (tx, mut rx) = oneshot::channel();
        let growth = matches!(ask, Ask::Grow(_));
        let slot = {
            let mut st = self.inner.lock();
            let id = st.next_id;
            st.next_id += 1;
            let w = Waiter {
                id,
                tenant: tenant.to_string(),
                units,
                ask,
                grant: tx,
                misfit_since: None,
            };
            if growth {
                st.growth.push_back(w);
            } else {
                st.queues
                    .entry(tenant.to_string())
                    .or_default()
                    .push_back(w);
            }
            QueueSlot {
                budget: &self.inner,
                tenant: tenant.to_string(),
                id,
                growth,
            }
        };
        // Cancel-safe: if this future is dropped mid-wait, `slot` leaves the queue, and a grant
        // already sitting in the channel is dropped with `rx`, returning its units.
        redispatch_settled(&self.inner).await;
        let wait = self.inner.max_wait;
        let deadline = Instant::now() + wait;
        let every = match &self.inner.capacity {
            Capacity::Fixed(_) => None,
            Capacity::Sampled { every, .. } => Some(*every),
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let step = every.map_or(left, |t| t.min(left));
            match tokio::time::timeout(step, &mut rx).await {
                Ok(Ok(Grant::Admitted(r))) => return Ok(r),
                Ok(Ok(Grant::NeverFits)) => return Err(Denied::NeverFits),
                Ok(Err(_)) => unreachable!("the sender lives in the queue until it is sent"),
                Err(_) if Instant::now() < deadline => redispatch_settled(&self.inner).await,
                Err(_) => break,
            }
        }
        if !slot.leave() {
            // Answered between the deadline and leaving the queue: take the answer.
            match rx.try_recv() {
                Ok(Grant::Admitted(r)) => return Ok(r),
                Ok(Grant::NeverFits) => return Err(Denied::NeverFits),
                Err(_) => {}
            }
        }
        let own_held = self.inner.lock().held.get(tenant).copied().unwrap_or(0);
        Err(Denied::WaitedOut(WaitedOut {
            waited: wait,
            own_held,
        }))
    }

    /// Grant `units` at once if they fit right now with nobody waiting, without waiting or
    /// sampling on a runtime (tests set up holdings with it).
    #[cfg(test)]
    pub fn reserve_now(&self, tenant: &str, units: u64) -> Option<Reservation> {
        let capacity = match &self.inner.capacity {
            Capacity::Fixed(total) => *total,
            Capacity::Sampled { sample, .. } => sample()?,
        };
        let mut st = self.inner.lock();
        if !st.queues.is_empty()
            || !st.growth.is_empty()
            || units > capacity.saturating_sub(st.held_total)
        {
            return None;
        }
        st.held_total += units;
        *st.held.entry(tenant.to_string()).or_default() += units;
        Some(Reservation {
            budget: self.inner.clone(),
            tenant: tenant.to_string(),
            units,
            group: None,
        })
    }

    /// Waiters queued right now, all tenants.
    #[cfg(test)]
    pub fn queued(&self) -> usize {
        let st = self.inner.lock();
        st.growth.len() + st.queues.values().map(VecDeque::len).sum::<usize>()
    }

    /// Tenants holding anything right now.
    #[cfg(test)]
    pub fn holders(&self) -> usize {
        self.inner.lock().held.len()
    }
}

#[cfg(test)]
#[path = "fair_admission_tests.rs"]
mod tests;
