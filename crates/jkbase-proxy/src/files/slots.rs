//! Who may download at once. A download holds a slot from before its lookup until its last byte is
//! sent, and strangers open downloads, so two things must hold whatever they do:
//!
//! - **A few projects can't take them all.** A project gets the same part of its own limit (the
//!   default, or one the operator set for it) as is free of the total ([`share`]), so its allowance
//!   shrinks as the slots fill, they never run out, and a project with few downloads gets in.
//! - **Visitors who hardly read can't lock anyone out.** At its allowance, a project's new download
//!   takes the slot of its slowest, if that one has kept us waiting for [`Slow::after`] and took
//!   less than [`Slow::bytes_per_sec`] meanwhile; if none of its own is slow, that of the slowest of
//!   the project with the most, if that has over twice as many (what many projects hold together
//!   leaves the next one next to nothing). While there is room nobody is ended for being slow (but
//!   by the pace every visitor must keep, `edge::visitor`). A project that holds its whole limit
//!   takes only its own: a small limit is not filled up from a larger one. One that holds more,
//!   its limit having been lowered, gets nothing for its slow ones until it is down to it.
//!
//! Strangers cause refusals as well, thousands a second, and all under one lock. So a project's
//! downloads are looked through for slow ones only every so often ([`Slow::look_every`]): one that
//! turned slow since then makes room a moment later.
//!
//! Only the time a chunk waits for the visitor counts: a download that waits for the disk or its
//! project's budget is slow through no fault of its visitor.

use crate::edge::visitor::Visitor;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a project may hold of something shared, of which `held` of `total` is taken: the same part
/// of `per_project` as is free, rounded up. (The edge's chunk memory is shared out alike,
/// `edge::room`.)
pub(super) fn share(per_project: usize, held: usize, total: usize) -> usize {
    (per_project * total.saturating_sub(held)).div_ceil(total.max(1))
}

/// When a download may be ended for a new one.
#[derive(Clone, Copy, Debug)]
pub struct Slow {
    pub after: Duration,
    pub bytes_per_sec: u64,
}

impl Slow {
    /// How long what was found slow in a project stands: a refusal in between looks at none of its
    /// downloads but those found. A small part of the time it takes to be slow, 1 s of 30.
    fn look_every(&self) -> Duration {
        self.after / 30
    }
}

/// How fast the visitor takes a download: whole windows of [`Slow::after`], in time spent waiting
/// for it, or shorter ones in which it took as much as a whole one asks, so that one who has sped up
/// is soon fast. Not the average since the start, which one fast minute would raise for hours.
#[derive(Default)]
struct Taking {
    /// A chunk was handed out then, and isn't sent yet.
    since: Option<(Instant, u64)>,
    waited: Duration,
    bytes: u64,
    /// Bytes a second in the last whole window.
    last: Option<f64>,
}

impl Taking {
    /// `None`: too early to tell.
    fn pace(&self, slow: &Slow, now: Instant) -> Option<f64> {
        let mut waited = self.waited;
        if let Some((at, bytes)) = self.since {
            let waiting = now.saturating_duration_since(at);
            // A window in itself. What came before may be no more than the socket's buffer filling
            // up, which a visitor who takes nothing gets as fast as any.
            if waiting >= slow.after {
                return Some(bytes as f64 / waiting.as_secs_f64().max(f64::MIN_POSITIVE));
            }
            waited += waiting;
        }
        if waited >= slow.after {
            return Some(self.bytes as f64 / waited.as_secs_f64().max(f64::MIN_POSITIVE));
        }
        self.last
    }
}

struct Download {
    taking: Mutex<Taking>,
    ended: AtomicBool,
    visitor: OnceLock<Visitor>,
}

impl Download {
    /// How fast it is taken, if that is slow.
    fn slow_pace(&self, slow: &Slow, now: Instant) -> Option<f64> {
        let pace = lock(&self.taking).pace(slow, now)?;
        (pace < slow.bytes_per_sec as f64).then_some(pace)
    }
}

/// What a project holds.
#[derive(Default)]
struct Held {
    downloads: HashMap<u64, Arc<Download>>,
    /// Those that were slow at `looked`, the slowest last. They may be gone or faster by now.
    slow: Vec<u64>,
    looked: Option<Instant>,
}

impl Held {
    /// The slowest one, and no longer among those found.
    fn slowest(&mut self, slow: &Slow, now: Instant) -> Option<u64> {
        let stands = |at| now.saturating_duration_since(at) < slow.look_every();
        if !self.looked.is_some_and(stands) {
            let pace = |(id, d): (&u64, &Arc<Download>)| Some((*id, d.slow_pace(slow, now)?));
            let mut found: Vec<_> = self.downloads.iter().filter_map(pace).collect();
            found.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
            self.slow = found.into_iter().map(|(id, _)| id).collect();
            self.looked = Some(now);
        }
        while let Some(id) = self.slow.pop() {
            let still = self.downloads.get(&id);
            if still.is_some_and(|d| d.slow_pace(slow, now).is_some()) {
                return Some(id);
            }
        }
        None
    }
}

#[derive(Default)]
struct State {
    held: usize,
    /// A project is present only while it holds some.
    projects: HashMap<Arc<str>, Held>,
    /// The same projects by how many they hold.
    by_size: BTreeSet<(usize, Arc<str>)>,
    /// The limits of the projects that have one of their own.
    own: HashMap<String, usize>,
    next: u64,
}

impl State {
    fn has(&self, project: &str) -> usize {
        (self.projects.get(project)).map_or(0, |its| its.downloads.len())
    }

    fn resized(&mut self, project: &Arc<str>, from: usize, to: usize) {
        self.by_size.remove(&(from, project.clone()));
        if to > 0 {
            self.by_size.insert((to, project.clone()));
        }
        self.held = self.held + to - from;
    }

    fn add(&mut self, project: &Arc<str>, download: Arc<Download>) -> u64 {
        let id = self.next;
        self.next += 1;
        let its = self.projects.entry(project.clone()).or_default();
        its.downloads.insert(id, download);
        let has = its.downloads.len();
        self.resized(project, has - 1, has);
        id
    }

    /// `None`: not there any more.
    fn remove(&mut self, project: &Arc<str>, id: u64) -> Option<Arc<Download>> {
        let its = self.projects.get_mut(project)?;
        let download = its.downloads.remove(&id)?;
        let has = its.downloads.len();
        if has == 0 {
            self.projects.remove(project);
        }
        self.resized(project, has + 1, has);
        Some(download)
    }

    /// End the slowest of the project's downloads. `false`: none is slow.
    fn end_slowest(&mut self, project: &Arc<str>, slow: &Slow, now: Instant) -> bool {
        let its = self.projects.get_mut(project);
        let Some(slowest) = its.and_then(|its| its.slowest(slow, now)) else {
            return false;
        };
        // Its slot is free from here on; its connection closes in a moment.
        let ended = self.remove(project, slowest);
        ended.inspect(|download| download.end()).is_some()
    }
}

pub(super) struct Slots {
    per_project: usize,
    total: usize,
    slow: Slow,
    state: Mutex<State>,
}

/// A download's slot, free again once dropped.
pub(super) struct Slot {
    slots: Arc<Slots>,
    project: Arc<str>,
    id: u64,
    download: Arc<Download>,
}

/// A slot, and whether a slow download was ended for it.
pub(super) struct Taken {
    pub(super) slot: Slot,
    pub(super) replaced: bool,
}

impl Slots {
    pub(super) fn new(per_project: usize, total: usize, slow: Slow) -> Self {
        Self {
            per_project,
            total,
            slow,
            state: Mutex::default(),
        }
    }

    /// The projects with a limit of their own, all of them; the rest have the default. Past a
    /// lowered one, downloads go on until the project asks for another: see [`Self::take`].
    pub(super) fn set_own(&self, own: HashMap<String, usize>) {
        lock(&self.state).own = own;
    }

    pub(super) fn own(&self, project: &str) -> Option<usize> {
        lock(&self.state).own.get(project).copied()
    }

    fn limit(&self, state: &State, project: &str) -> usize {
        state.own.get(project).copied().unwrap_or(self.per_project)
    }

    /// `None`: the project is at its allowance, and nobody slow is there to make room.
    pub(super) fn take(self: &Arc<Self>, project: &str) -> Option<Taken> {
        self.take_at(project, Instant::now())
    }

    fn take_at(self: &Arc<Self>, project: &str, now: Instant) -> Option<Taken> {
        let project: Arc<str> = Arc::from(project);
        let mut state = lock(&self.state);
        let state = &mut *state;
        let limit = self.limit(state, &project);
        // The limit was lowered: one in for one out would keep the old number for as long as
        // somebody opens stalled ones.
        while state.has(&project) > limit {
            if !state.end_slowest(&project, &self.slow, now) {
                return None;
            }
        }
        let has = state.has(&project);
        let replaced = has >= share(limit, state.held, self.total);
        if replaced && !self.make_room(state, &project, has, limit, now) {
            return None;
        }
        let download = Arc::new(Download {
            taking: Mutex::default(),
            ended: AtomicBool::new(false),
            visitor: OnceLock::new(),
        });
        let id = state.add(&project, download.clone());
        Some(Taken {
            slot: Slot {
                slots: self.clone(),
                project,
                id,
                download,
            },
            replaced,
        })
    }

    /// End a slow download for one more of `project`, which has `has`. `false`: there is none.
    fn make_room(
        &self,
        state: &mut State,
        project: &Arc<str>,
        has: usize,
        limit: usize,
        now: Instant,
    ) -> bool {
        if state.end_slowest(project, &self.slow, now) {
            return true;
        }
        if has >= limit {
            return false;
        }
        let Some((most, whose)) = state.by_size.last().cloned() else {
            return false;
        };
        most > 2 * has && state.end_slowest(&whose, &self.slow, now)
    }

    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        lock(&self.state).held
    }
}

impl Download {
    fn end(&self) {
        self.ended.store(true, Ordering::Release);
        // It may hold a chunk the visitor never takes, so its body may never be asked again.
        if let Some(visitor) = self.visitor.get() {
            visitor.cut();
        }
    }
}

impl Slot {
    /// Who it is sent to: whose connection closes if the slot goes to another.
    pub(super) fn sent_to(&self, visitor: &Visitor) {
        let _ = self.download.visitor.set(visitor.clone());
    }

    /// The slot went to another download.
    pub(super) fn is_lost(&self) -> bool {
        self.download.ended.load(Ordering::Acquire)
    }

    /// A chunk goes out.
    pub(super) fn handed(&self, bytes: u64) {
        self.handed_at(bytes, Instant::now());
    }

    fn handed_at(&self, bytes: u64, now: Instant) {
        lock(&self.download.taking).since = Some((now, bytes));
    }

    /// The visitor's side took what was handed out, if anything was.
    pub(super) fn sent(&self) {
        self.sent_at(Instant::now());
    }

    fn sent_at(&self, now: Instant) {
        let mut taking = lock(&self.download.taking);
        let Some((at, bytes)) = taking.since.take() else {
            return;
        };
        taking.waited += now.saturating_duration_since(at);
        taking.bytes += bytes;
        let slow = &self.slots.slow;
        let enough = slow.bytes_per_sec as f64 * slow.after.as_secs_f64();
        if taking.waited >= slow.after || taking.bytes as f64 >= enough {
            let waited = taking.waited.as_secs_f64().max(f64::MIN_POSITIVE);
            taking.last = Some(taking.bytes as f64 / waited);
            (taking.waited, taking.bytes) = (Duration::ZERO, 0);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Not there: it went to another.
        lock(&self.slots.state).remove(&self.project, self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOW: Slow = Slow {
        after: Duration::from_secs(30),
        bytes_per_sec: 1000,
    };

    #[test]
    fn projects_that_take_all_they_can_leave_some_for_the_next() {
        let slots = Arc::new(Slots::new(1024, 8192, SLOW));
        let t = Instant::now();
        let take_all = |project: &str, at| {
            let all = std::iter::from_fn(|| slots.take_at(project, at)).take(2000);
            all.map(|taken| taken.slot).collect::<Vec<_>>()
        };
        let mut held: Vec<_> = (0..20).map(|n| take_all(&format!("p{n}"), t)).collect();
        // An installer's worth and more.
        let next = take_all("next", t);
        assert!(next.len() >= 48, "{}", next.len());
        // Enough projects fill it all the same; those that stall make room.
        held.extend((20..200).map(|n| take_all(&format!("p{n}"), t)));
        assert_eq!(slots.held(), 8192);
        assert!(slots.take_at("late", t).is_none());
        held.iter().flatten().for_each(|slot| slot.handed_at(1, t));
        let late = t + SLOW.after;
        let got: Vec<_> = (0..48).map_while(|_| slots.take_at("late", late)).collect();
        assert_eq!((got.len(), slots.held()), (48, 8192));
        drop((held, next, got));
        assert_eq!(slots.held(), 0);
    }

    #[test]
    fn at_the_allowance_the_slowest_makes_room_and_no_other_does() {
        let slots = Arc::new(Slots::new(4, 100, SLOW));
        let t = Instant::now();
        let at = |secs| t + Duration::from_secs(secs);
        let take = |at| slots.take_at("p", at);
        let [stalled, slow, fine] = [0; 3].map(|_| take(t).unwrap().slot);
        // Waits for the disk all along: not its visitor's doing.
        let _reading = take(t).unwrap().slot;
        for (slot, bytes) in [(&stalled, 1), (&slow, 20_000), (&fine, 40_000)] {
            slot.handed_at(bytes, t);
        }
        for slot in [&slow, &fine] {
            slot.sent_at(at(29));
            slot.handed_at(1, at(29));
        }
        assert!(take(at(29)).is_none(), "too early to tell");
        for gone in [&stalled, &slow] {
            let new = take(at(31)).unwrap();
            assert!(new.replaced && gone.is_lost());
            std::mem::forget(new);
        }
        assert!(take(at(31)).is_none(), "the rest are fast enough");
        assert!(!fine.is_lost());
        // What one lost isn't given back a second time.
        assert_eq!(slots.held(), 4);
        drop((stalled, slow));
        assert_eq!(slots.held(), 4);
        // Another project has its own.
        assert!(!slots.take_at("q", at(31)).unwrap().replaced);
    }

    #[test]
    fn a_fast_start_does_not_make_up_for_a_stall() {
        let slots = Arc::new(Slots::new(1, 100, SLOW));
        let t = Instant::now();
        let slot = slots.take_at("p", t).unwrap().slot;
        slot.handed_at(1 << 40, t);
        slot.sent_at(t + Duration::from_secs(1));
        slot.handed_at(1, t + Duration::from_secs(1));
        assert!(slots.take_at("p", t + Duration::from_secs(30)).is_none());
        assert!(slots.take_at("p", t + Duration::from_secs(31)).is_some());
    }
}
