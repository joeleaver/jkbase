//! Whose turn it is to copy an index, and who may keep a copy half done
//! ([`super::files_copy`] does the copying). Pure bookkeeping, in memory only.
//!
//! **Everything is shared by owner first** ([`Owner`]), then among that owner's projects:
//! turns, places and the queue for a place. A tenant is untrusted and may hold any number of
//! projects, so nothing here counts projects against anyone but their owner.
//!
//! - **Turns** go round the owners. A turn is one budget of time, spent on as many of the
//!   owner's projects as fit, in id order from the one after the last it reached; a copy cut
//!   off with less than a whole turn starts again, first in the next. A turn that ran over
//!   (one step can't be cut short) is charged: its owner sits out one turn per whole further
//!   budget it took ([`Turns::charge`]), forgiven once nobody has work left.
//! - **Places.** A copy that outlasts a whole turn waits half done, its staged index on disk. An
//!   owner has at most one such copy, and all owners together `max`.
//! - **The queue** for a place holds owners, not projects, first come first served. An owner
//!   enters once however many projects it wants a place for, and again at the back when its
//!   copy ends, so it can't stand in line ahead of itself.
//!
//! **Worst delays.** `B` is a turn's budget, `L` the longest single step of a copy
//! ([`super::copy_job`]), `W` a round's copy time, `P` the time from one round to the next, `A`
//! the owners with a copy due or under way (or so many projects that looking through them
//! takes a turn), `G` those of them with one that outlasts a turn,
//! `K` = `max`, `H` the age an unfinished copy is dropped at:
//!
//! - an owner's next turn starts within `R = ceil(A * (B + L) / W) * P`;
//! - a project whose copy fits in a turn is copied within `R * (2 + 2 * own / B)`, `own` being
//!   the work its own owner has ahead of it (a copy cut short at a turn's end is done again);
//! - a bigger one, `t` of work, waits at most `ceil(max(0, G - K) / K) * (H + R + P)` for a
//!   place, then takes `ceil(t / B)` passes over its owner's projects, `R` each if it is the
//!   only one with work. It must end within `H`, so `t` up to about `B * H / R` can finish.
//!
//! An owner that ran over waits for its own debt besides. No other owner's number of projects
//! appears. `A` and `G` do, and **nothing caps them**: registration is open, so one person
//! with many accounts is many owners, each worth one share. `P` holds the rest of the round,
//! whose database copies are not capped either.
//!
//! **Changes under way.** [`Turns::begin`] drops whatever belongs to a project that is gone or
//! now has another owner (a delete and a new registration: ownership never moves otherwise),
//! so no place outlives its project or is held in another owner's name. A restart forgets it
//! all: half-done copies start again, and the bounds count from the restart.

use jkbase_control::store::{LedgerOwner, Project};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Duration;

/// Who a project's copies count against: its tenant, or itself if it has none, exactly as its
/// backup bytes do ([`LedgerOwner::of`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Owner {
    Tenant(String),
    Project(String),
}

impl Owner {
    pub(crate) fn of(p: &Project) -> Self {
        match LedgerOwner::of(p.tenant_id.as_deref(), &p.id) {
            LedgerOwner::Tenant(t) => Self::Tenant(t.to_string()),
            LedgerOwner::Project(p) => Self::Project(p.to_string()),
        }
    }
}

/// The owners still to serve this round, next first, each with its projects to try.
pub(crate) type Ring = VecDeque<(Owner, VecDeque<String>)>;

/// What carries over between rounds; `J` is a half-done copy.
pub(crate) struct Turns<J> {
    /// The owner served last, and per owner the project reached last.
    after: Option<Owner>,
    reached: HashMap<Owner, String>,
    /// Turns an owner sits out for one that ran over.
    owed: HashMap<Owner, u32>,
    /// The one copy each owner may have half done, and whose it is.
    half_done: HashMap<Owner, (String, J)>,
    /// Projects whose copy outlasts a turn and has no place, longest waiting first.
    big: HashMap<Owner, VecDeque<String>>,
    /// Owners with a project in `big` and nothing half done, longest waiting first.
    queue: VecDeque<Owner>,
}

impl<J> Default for Turns<J> {
    fn default() -> Self {
        Self {
            after: None,
            reached: HashMap::new(),
            owed: HashMap::new(),
            half_done: HashMap::new(),
            big: HashMap::new(),
            queue: VecDeque::new(),
        }
    }
}

/// `sorted` from the first item past `after`, the ones up to it last.
fn rotate<T, K: Ord>(sorted: Vec<T>, after: Option<&K>, key: impl Fn(&T) -> &K) -> VecDeque<T> {
    let n = after.map_or(0, |a| sorted.partition_point(|t| key(t) <= a));
    let mut out = VecDeque::from(sorted);
    out.rotate_left(n);
    out
}

impl<J> Turns<J> {
    /// Start a round over `projects`: forget what is no longer theirs (module docs), and line
    /// the owners up from the one after the last served.
    pub(crate) fn begin(&mut self, projects: &[Project]) -> Ring {
        let mut owners: BTreeMap<Owner, Vec<String>> = BTreeMap::new();
        for p in projects {
            owners.entry(Owner::of(p)).or_default().push(p.id.clone());
        }
        owners.values_mut().for_each(|ids| ids.sort_unstable());
        let has = |o: &Owner, pid: &String| {
            owners
                .get(o)
                .is_some_and(|ids| ids.binary_search(pid).is_ok())
        };
        self.reached.retain(|o, _| owners.contains_key(o));
        self.owed.retain(|o, _| owners.contains_key(o));
        self.half_done.retain(|o, (pid, _)| has(o, pid));
        self.big.retain(|o, pids| {
            pids.retain(|pid| has(o, pid));
            !pids.is_empty()
        });
        self.queue.retain(|o| self.big.contains_key(o));
        // An owner whose half-done copy just went may want the place for another.
        let wanting: Vec<&Owner> = owners.keys().filter(|o| self.big.contains_key(o)).collect();
        wanting.into_iter().for_each(|o| self.settle(o));
        let ring = rotate(
            owners.into_iter().collect(),
            self.after.as_ref(),
            |(o, _)| o,
        );
        ring.into_iter()
            .map(|(o, ids)| {
                let ids = rotate(ids, self.reached.get(&o), |id| id);
                (o, ids)
            })
            .collect()
    }

    /// `owner`'s visit comes up. `false` if it sits this one out, paying for a turn that ran
    /// over; either way the next round goes on after it.
    pub(crate) fn visit(&mut self, owner: &Owner) -> bool {
        self.after = Some(owner.clone());
        match self.owed.get_mut(owner) {
            None => true,
            Some(n) => {
                *n -= 1;
                if *n == 0 {
                    self.owed.remove(owner);
                }
                false
            }
        }
    }

    /// `owner`'s turn reached `pid`: its next one starts after it.
    pub(crate) fn reach(&mut self, owner: &Owner, pid: &str) {
        self.reached.insert(owner.clone(), pid.to_string());
    }

    /// `owner`'s turn took `took` of a `budget`: past two, it owes the whole ones beyond the
    /// first. (Up to two is a step that began in time and ran on, as any may.)
    pub(crate) fn charge(&mut self, owner: &Owner, took: Duration, budget: Duration) {
        let turns = took.as_nanos().checked_div(budget.as_nanos()).unwrap_or(0);
        let over = u32::try_from(turns).unwrap_or(u32::MAX).saturating_sub(1);
        if over > 0 {
            self.owed.insert(owner.clone(), over);
        }
    }

    /// Nobody has work left: nobody was kept waiting, so nothing is owed.
    pub(crate) fn idle(&mut self) {
        self.owed.clear();
    }

    /// Whether `pid`, with nothing half done, may keep a copy so: its owner has no other, no
    /// project of that owner's waited longer, and a place is free once every owner queued
    /// before it has one.
    pub(crate) fn has_place(&self, owner: &Owner, pid: &str, max: usize) -> bool {
        let first = self.big.get(owner).and_then(|b| b.front());
        let before = self.queue.iter().position(|o| o == owner);
        !self.half_done.contains_key(owner)
            && first.is_none_or(|f| f == pid)
            && self.half_done.len() + before.unwrap_or(self.queue.len()) < max
    }

    /// Whether a turn would be wasted on `pid`: known to outlast one, with no place yet.
    pub(crate) fn waits(&self, owner: &Owner, pid: &str, max: usize) -> bool {
        self.big
            .get(owner)
            .is_some_and(|b| b.iter().any(|p| p == pid))
            && !self.has_place(owner, pid, max)
    }

    /// `pid`'s half-done copy, to carry on: [`Turns::keep`] it again or [`Turns::ended`].
    pub(crate) fn take(&mut self, owner: &Owner, pid: &str) -> Option<J> {
        self.half_done.get(owner).filter(|(p, _)| p == pid)?;
        self.half_done.remove(owner).map(|(_, job)| job)
    }

    /// `pid`'s copy waits half done, in its owner's place.
    pub(crate) fn keep(&mut self, owner: &Owner, pid: &str, job: J) {
        self.half_done.insert(owner.clone(), (pid.to_string(), job));
        self.unlist(owner, pid);
    }

    /// `pid`'s copy outlasts a turn and has no place: it queues for one.
    pub(crate) fn want_place(&mut self, owner: &Owner, pid: &str) {
        let big = self.big.entry(owner.clone()).or_default();
        if !big.iter().any(|p| p == pid) {
            big.push_back(pid.to_string());
        }
        self.settle(owner);
    }

    /// `pid`'s copy ended, or it had none to make: it needs no place.
    pub(crate) fn ended(&mut self, owner: &Owner, pid: &str) {
        self.unlist(owner, pid);
    }

    fn unlist(&mut self, owner: &Owner, pid: &str) {
        if let Some(big) = self.big.get_mut(owner) {
            big.retain(|p| p != pid);
            if big.is_empty() {
                self.big.remove(owner);
            }
        }
        self.settle(owner);
    }

    /// Queue `owner` if it wants a place and has none, at the back unless queued already;
    /// take it out if not.
    fn settle(&mut self, owner: &Owner) {
        let wants = self.big.contains_key(owner) && !self.half_done.contains_key(owner);
        let queued = self.queue.contains(owner);
        if wants && !queued {
            self.queue.push_back(owner.clone());
        } else if !wants && queued {
            self.queue.retain(|o| o != owner);
        }
    }

    /// Copies half done.
    #[cfg(test)]
    pub(crate) fn half_done(&self) -> usize {
        self.half_done.len()
    }

    /// Whether nothing is half done and nobody waits for a place.
    #[cfg(test)]
    pub(crate) fn is_clear(&self) -> bool {
        self.half_done.is_empty() && self.big.is_empty() && self.queue.is_empty()
    }

    /// `pid`'s half-done copy, whoever owns it.
    #[cfg(test)]
    pub(crate) fn job(&self, pid: &str) -> Option<&J> {
        self.half_done
            .values()
            .find(|(p, _)| p == pid)
            .map(|(_, j)| j)
    }
}

#[cfg(test)]
#[path = "copy_turns_tests.rs"]
mod tests;
