//! Whose turn it is to copy an index, and who may keep a copy half done
//! ([`super::files_copy`] does the copying). Pure bookkeeping, in memory only. Sending files
//! shares its turns the same way, without the places ([`super::files_round`]).
//!
//! **Everything is shared by owner first** ([`Owner`]), then among that owner's projects:
//! turns, places and the queue for a place. A tenant is untrusted and may hold any number of
//! projects, so nothing here counts projects against anyone but their owner.
//!
//! - **Turns** go round the owners. A turn is one budget of time, spent on as many of the
//!   owner's projects as fit, in id order from the one after the last it reached; a copy cut
//!   off with less than a whole turn starts again, first of these in the next. A turn that ran
//!   over (one step can't be cut short) is charged: its owner sits out one turn per whole
//!   further budget it took ([`Turns::charge`]), forgiven once nobody has work left.
//! - **A whole turn owed** ([`Turns::owe_whole`]): files' passes only. A project that got nowhere
//!   in what its owner's others left of a turn starts that owner's next round, before the others
//!   and out of their order. That moves turns between projects of one owner, never to an owner.
//! - **Places.** A copy that outlasts a whole turn waits half done, its staged index on disk. An
//!   owner has at most one such copy, and all owners together `max`. One not finished in time is
//!   dropped before the next turn, whoever's that is ([`Turns::drop_overdue`]), so a place is
//!   never held longer because its owner has many projects to get round.
//! - **The queue** for a place holds owners, not projects, first come first served. An owner
//!   enters once however many projects it wants a place for, and its spot is for the first of
//!   those alone: when that one's copy ends, fails, is dropped or turns out not to be due, or the
//!   project is gone, the owner goes to the back. So it can't stand in line ahead of itself, nor
//!   keep a free place waiting for one project after another. Whoever a place comes free for is
//!   back in the round at once, though it had nothing left to do there ([`Turns::rejoin`]).
//! - **Every other turn** of an owner with a place, held or free for it, starts with that copy
//!   ([`Turns::start`]); the turns between start with its other projects, that copy last. Always
//!   first, a copy that takes a day would stop its owner's small ones for the day; only in id
//!   order, it would hold its place through a pass over all of them. It is taken out of order, so
//!   it doesn't move where the others go on from.
//!
//! **Worst delays.** `B` is a turn's budget, `L` the longest single step of a copy
//! ([`super::copy_job`]), `W` a round's copy time, `P` the time from one round to the next, `A`
//! the owners with a copy due or under way (or so many projects that looking through them
//! takes a turn), `G` those of them with one that outlasts a turn,
//! `K` = `max`, `H` the age an unfinished copy is dropped at:
//!
//! - an owner's next turn starts within `R = ceil(A * (B + L) / W) * P`, and `1 + floor(L / B)`
//!   times that if its last ran over; read `R` so below, for that owner and for those behind it in
//!   the queue;
//! - a project whose copy fits in a turn is copied in a turn that starts within
//!   `R * (4 + 4 * own / B)`, `own` being the work its own owner has ahead of it, the big copy in
//!   its place aside. That is `2 + 2 * own / B` turns, as a copy cut short at a turn's end is done
//!   again, and only every other turn is sure to be theirs; half that if the owner has no big one;
//! - a bigger one is found to be so within the same, and queues. It waits at most
//!   `2 * R + ceil(max(0, G - K) / K) * (H + P + R)` to start in a place: those ahead hold each
//!   place for `H`, up to `P` more until the drop, and leave it free for `R` until the next
//!   one's turn; `2 * R` is one turn that may be its owner's others', and its own. An owner's
//!   several go one at a time, each waiting anew;
//! - then `t` of work takes at most `2 * ceil(t / B)` turns, `R` each, however many other
//!   projects its owner has. It must end within `H`, so `t` up to about `B * H / (2 * R)` can
//!   finish. One that needs more is dropped at `H` each time and may never be copied.
//!
//! `L` was 4 minutes for a million objects on an NVMe disk, and `t` 8 ([`super::copy_job`]);
//! production's disks are not measured.
//!
//! No other owner's number of projects appears, and an owner's own only in `own`. `A` and `G` do,
//! and **nothing caps them**: registration is open, so one person with many accounts is many
//! owners, each worth one share, and enough of them keep a very large project's copy from ever
//! ending in time. `P` holds the rest of the lane's round
//! ([`super::lanes`]): retire notes and the control store. Other lanes don't lengthen it but by the
//! share of the read limit they take, which makes `L` and `t` up to three times as long,
//! and five times while the disks' two lanes upload.
//!
//! **Changes under way.** [`Turns::begin`] drops whatever belongs to a project that is gone or
//! now has another owner (a delete and a new registration: ownership never moves otherwise),
//! so no place outlives its project or is held in another owner's name. A restart forgets it
//! all: half-done copies start again, and the bounds count from the restart.

use jkbase_control::store::{LedgerOwner, Project};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::Duration;

/// Who a project's copies count against: its tenant, or itself if it has none, exactly as its
/// backup bytes do ([`LedgerOwner::of`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Owner {
    Tenant(String),
    Project(String),
    /// A tenant's mail disks, apart from its apps' ([`super::disk_round`]).
    Mail(String),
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
    /// Owners whose last turn started with their big copy: the next starts with their others.
    big_last: HashSet<Owner>,
    /// Turns an owner sits out for one that ran over.
    owed: HashMap<Owner, u32>,
    /// Projects an owner's next turns start with, longest owed first.
    whole: HashMap<Owner, VecDeque<String>>,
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
            big_last: HashSet::new(),
            owed: HashMap::new(),
            whole: HashMap::new(),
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
        self.begin_of(projects.iter().map(|p| (Owner::of(p), p.id.clone())))
    }

    /// [`Self::begin`], over things that each say whose they are.
    pub(crate) fn begin_of(&mut self, things: impl Iterator<Item = (Owner, String)>) -> Ring {
        let mut owners: BTreeMap<Owner, Vec<String>> = BTreeMap::new();
        for (owner, id) in things {
            owners.entry(owner).or_default().push(id);
        }
        owners.values_mut().for_each(|ids| ids.sort_unstable());
        let has = |o: &Owner, pid: &String| {
            owners
                .get(o)
                .is_some_and(|ids| ids.binary_search(pid).is_ok())
        };
        self.reached.retain(|o, _| owners.contains_key(o));
        self.big_last.retain(|o| owners.contains_key(o));
        self.owed.retain(|o, _| owners.contains_key(o));
        self.whole.retain(|o, pids| {
            pids.retain(|pid| has(o, pid));
            !pids.is_empty()
        });
        self.half_done.retain(|o, (pid, _)| has(o, pid));
        self.big.retain(|o, pids| {
            let first = pids.front().cloned();
            pids.retain(|pid| has(o, pid));
            if pids.front() != first.as_ref() {
                self.queue.retain(|q| q != o); // the spot was that project's
            }
            !pids.is_empty()
        });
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
                let mut todo = rotate(ids, self.reached.get(&o), |id| id);
                if let Some(first) = self.whole.get(&o) {
                    todo.retain(|id| !first.contains(id));
                    todo = first.iter().cloned().chain(todo).collect();
                }
                (o, todo)
            })
            .collect()
    }

    /// Drop every half-done copy that is `overdue`, and queue its project for a place again, at
    /// the back. Returns them, and whose they were.
    pub(crate) fn drop_overdue(&mut self, overdue: impl Fn(&J) -> bool) -> Vec<(Owner, String, J)> {
        let mut late: Vec<(Owner, String, J)> = self
            .half_done
            .extract_if(|_, (_, job)| overdue(job))
            .map(|(o, (pid, job))| (o, pid, job))
            .collect();
        late.sort_unstable_by(|a, b| a.0.cmp(&b.0)); // one an owner
        for (owner, pid, _) in &late {
            self.want_place(owner, pid);
        }
        late
    }

    /// Put every project a place is free for back in the round, if it was passed over while
    /// there was none: its owner where its turn would have been, so nobody's comes later.
    pub(crate) fn rejoin(&self, ring: &mut Ring, max: usize) {
        let free = max.saturating_sub(self.half_done.len());
        for owner in self.queue.iter().take(free) {
            let Some(pid) = self.big.get(owner).and_then(|b| b.front()) else {
                continue;
            };
            if let Some((_, todo)) = ring.iter_mut().find(|(o, _)| o == owner) {
                if !todo.contains(pid) {
                    todo.push_back(pid.clone());
                }
                continue;
            }
            let order = |o: &Owner| (self.after.as_ref().is_some_and(|a| o <= a), o.clone());
            let at = ring.partition_point(|(o, _)| order(o) < order(owner));
            ring.insert(at, (owner.clone(), VecDeque::from([pid.clone()])));
        }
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

    /// `owner`'s turn starts: move the project that holds its place, or that one is free for,
    /// to the front of `todo`, or to the back if the last turn started with it. Returns that
    /// project: out of order, so not to be [`Turns::reach`]ed.
    pub(crate) fn start(
        &mut self,
        owner: &Owner,
        todo: &mut VecDeque<String>,
        max: usize,
    ) -> Option<String> {
        let others_first = self.big_last.remove(owner);
        let pid = match self.half_done.get(owner) {
            Some((pid, _)) => pid,
            None => {
                let first = self.big.get(owner)?.front()?;
                self.has_place(owner, first, max).then_some(first)?
            }
        };
        let at = todo.iter().position(|p| p == pid)?;
        let pid = todo.remove(at)?;
        if others_first && !todo.is_empty() {
            todo.push_back(pid.clone());
        } else {
            todo.push_front(pid.clone());
            self.big_last.insert(owner.clone());
        }
        Some(pid)
    }

    /// `owner`'s turn reached `pid`: the next one goes on after it.
    pub(crate) fn reach(&mut self, owner: &Owner, pid: &str) {
        self.reached.insert(owner.clone(), pid.to_string());
    }

    /// `pid` is to start a turn of `owner`'s: the next round's, or after those owed one before.
    pub(crate) fn owe_whole(&mut self, owner: &Owner, pid: &str) {
        if !self.is_owed_whole(owner, pid) {
            let owed = self.whole.entry(owner.clone()).or_default();
            owed.push_back(pid.to_string());
        }
    }

    /// Whether it is owed that: out of order, so not to be [`Turns::reach`]ed.
    pub(crate) fn is_owed_whole(&self, owner: &Owner, pid: &str) -> bool {
        let owed = self.whole.get(owner);
        owed.is_some_and(|w| w.iter().any(|p| p == pid))
    }

    /// `pid` had its whole turn, or needs none.
    pub(crate) fn had_whole(&mut self, owner: &Owner, pid: &str) {
        if let Some(owed) = self.whole.get_mut(owner) {
            owed.retain(|p| p != pid);
            if owed.is_empty() {
                self.whole.remove(owner);
            }
        }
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

    /// `pid`'s copy ended, or it had none to make: it needs no place. If it was in line for one,
    /// its owner's spot goes with it.
    pub(crate) fn ended(&mut self, owner: &Owner, pid: &str) {
        let listed = |b: &VecDeque<String>| b.iter().any(|p| p == pid);
        if self.big.get(owner).is_some_and(listed) {
            self.queue.retain(|o| o != owner);
        }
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

    /// The same, to make it older.
    #[cfg(test)]
    pub(crate) fn job_mut(&mut self, pid: &str) -> Option<&mut J> {
        self.half_done
            .values_mut()
            .find(|(p, _)| p == pid)
            .map(|(_, j)| j)
    }
}

#[cfg(test)]
#[path = "copy_turns_delay_tests.rs"]
mod delay_tests;
#[cfg(test)]
#[path = "copy_turns_tests.rs"]
mod tests;
