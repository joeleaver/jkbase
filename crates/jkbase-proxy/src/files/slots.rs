//! Who may download at once. A download holds a slot from before its lookup until its last byte is
//! sent, and strangers open downloads, so two things must hold whatever they do:
//!
//! - **A few projects can't take them all.** A project gets the same part of its own limit (the
//!   default, or one the operator set for it) as is free of the total ([`share`]), so its allowance shrinks as the slots fill, they never run out,
//!   and a project with few downloads gets in.
//! - **Visitors who hardly read can't lock anyone out.** At its allowance, a project's new download
//!   takes the slot of its slowest, if that one has kept us waiting for [`Slow::after`] and took
//!   less than [`Slow::bytes_per_sec`] meanwhile; if none of its own is slow, that of the slowest of
//!   the project with the most, if that has over twice as many (what many projects hold together
//!   leaves the next one next to nothing). While there is room nobody is ended for being slow (but
//!   by the pace every visitor must keep, `edge::visitor`). A project that holds its whole limit
//!   takes only its own: a small limit is not filled up from a larger one.
//!
//! Only the time a chunk waits for the visitor counts: a download that waits for the disk or its
//! project's budget is slow through no fault of its visitor.

use crate::edge::visitor::Visitor;
use std::collections::HashMap;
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

#[derive(Default)]
struct State {
    held: usize,
    /// A project is present only while it holds some.
    projects: HashMap<String, HashMap<u64, Arc<Download>>>,
    /// The limits of the projects that have one of their own.
    own: HashMap<String, usize>,
    next: u64,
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
    project: String,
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

    /// The projects with a limit of their own, all of them; the rest have the default. Downloads
    /// running past a lowered one go on.
    pub(super) fn set_own(&self, own: HashMap<String, usize>) {
        lock(&self.state).own = own;
    }

    fn limit(&self, state: &State, project: &str) -> usize {
        state.own.get(project).copied().unwrap_or(self.per_project)
    }

    /// `None`: the project is at its allowance, and nobody slow is there to make room.
    pub(super) fn take(self: &Arc<Self>, project: &str) -> Option<Taken> {
        self.take_at(project, Instant::now())
    }

    fn take_at(self: &Arc<Self>, project: &str, now: Instant) -> Option<Taken> {
        let mut state = lock(&self.state);
        let share = share(self.limit(&state, project), state.held, self.total);
        let has = state.projects.get(project).map_or(0, HashMap::len);
        let replaced = has >= share;
        if replaced {
            let (whose, slowest) = self.to_replace(&state, project, has, now)?;
            // Its slot is the new one's from here on; its connection closes in a moment.
            let its = state.projects.get_mut(&whose)?;
            its.remove(&slowest)?.end();
            if its.is_empty() {
                state.projects.remove(&whose);
            }
        } else {
            state.held += 1;
        }
        let download = Arc::new(Download {
            taking: Mutex::default(),
            ended: AtomicBool::new(false),
            visitor: OnceLock::new(),
        });
        let id = state.next;
        state.next += 1;
        let its = state.projects.entry(project.to_string()).or_default();
        its.insert(id, download.clone());
        Some(Taken {
            slot: Slot {
                slots: self.clone(),
                project: project.to_string(),
                id,
                download,
            },
            replaced,
        })
    }

    /// Whose download makes room for one more of `project`, which has `has`, and which one.
    fn to_replace(
        &self,
        state: &State,
        project: &str,
        has: usize,
        now: Instant,
    ) -> Option<(String, u64)> {
        let own = state.projects.get(project);
        if let Some(slowest) = own.and_then(|its| self.slowest(its, now)) {
            return Some((project.to_string(), slowest));
        }
        if has >= self.limit(state, project) {
            return None;
        }
        let (whose, most) = state.projects.iter().max_by_key(|(_, its)| its.len())?;
        let slowest = self.slowest(most, now).filter(|_| most.len() > 2 * has);
        Some((whose.clone(), slowest?))
    }

    fn slowest(&self, of: &HashMap<u64, Arc<Download>>, now: Instant) -> Option<u64> {
        let pace = |(id, d): (&u64, &Arc<Download>)| {
            let pace = lock(&d.taking).pace(&self.slow, now)?;
            (pace < self.slow.bytes_per_sec as f64).then_some((*id, pace))
        };
        let slowest = of
            .iter()
            .filter_map(pace)
            .min_by(|a, b| a.1.total_cmp(&b.1));
        slowest.map(|(id, _)| id)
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
        let mut state = lock(&self.slots.state);
        let Some(its) = state.projects.get_mut(&self.project) else {
            return;
        };
        // Not there: it went to another.
        let had = its.remove(&self.id).is_some();
        if its.is_empty() {
            state.projects.remove(&self.project);
        }
        state.held -= usize::from(had);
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
