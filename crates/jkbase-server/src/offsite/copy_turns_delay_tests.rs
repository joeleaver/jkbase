//! The worst delays the module docs promise, over days of made-up rounds: the turns of
//! `files_copy::copy_round` in miniature, a minute a step, a copy being its age and work done.

use super::tests::of;
use super::*;

/// All in minutes, as in the module docs.
const B: u64 = 5;
const L: u64 = 1;
const W: u64 = 30;
const P: u64 = 85;
const H: u64 = 24 * 60;
const K: usize = 4;

#[derive(Clone, Copy)]
struct Work {
    needs: u64,
    /// Due again as soon as copied.
    again: bool,
}

/// When things happened to one project.
#[derive(Debug, Default, Clone, Copy)]
struct Times {
    queued: Option<u64>,
    placed: Option<u64>,
    copied: Option<u64>,
}

struct Sim {
    now: u64,
    turns: Turns<(u64, u64)>,
    projects: Vec<Project>,
    work: HashMap<String, Work>,
    times: HashMap<String, Times>,
}

impl Sim {
    fn new() -> Self {
        Self {
            now: 0,
            turns: Turns::default(),
            projects: Vec::new(),
            work: HashMap::new(),
            times: HashMap::new(),
        }
    }

    fn add(&mut self, owner: &str, pid: &str, needs: u64, again: bool) {
        self.projects.extend(of(owner, &[pid]));
        self.work.insert(pid.into(), Work { needs, again });
    }

    /// `pid`'s copy until `deadline`, at least a step; whether it ended, or was never due.
    fn copy(&mut self, owner: &Owner, pid: &str, deadline: u64, whole: bool) -> bool {
        let held = self.turns.take(owner, pid);
        let work = self.work[pid];
        let times = self.times.entry(pid.into()).or_default();
        if held.is_none() && times.copied.is_some() && !work.again {
            return true;
        }
        let may_pause = held.is_some() || (whole && self.turns.has_place(owner, pid, K));
        let (at, mut done) = held.unwrap_or((self.now, 0));
        if may_pause {
            times.placed.get_or_insert(self.now);
        }
        while done < work.needs {
            (self.now, done) = (self.now + L, done + L);
            if self.now >= deadline && done < work.needs {
                if may_pause {
                    self.turns.keep(owner, pid, (at, done));
                } else if whole {
                    times.queued.get_or_insert(self.now);
                    self.turns.want_place(owner, pid);
                }
                return false;
            }
        }
        times.copied.get_or_insert(self.now);
        true
    }

    fn round(&mut self) {
        let began = self.now;
        let mut ring = self.turns.begin(&self.projects);
        loop {
            let now = self.now;
            self.turns.drop_overdue(|(at, _)| now - at >= H);
            assert!(self.turns.half_done() <= K);
            self.turns.rejoin(&mut ring, K);
            if now - began >= W {
                break;
            }
            let Some((owner, mut todo)) = ring.pop_front() else {
                break;
            };
            assert!(self.turns.visit(&owner), "no turn runs over here");
            let big = self.turns.start(&owner, &mut todo, K);
            let deadline = now + B;
            let mut whole = true;
            while let Some(pid) = todo.pop_front() {
                if !self.turns.waits(&owner, &pid, K) {
                    let ended = self.copy(&owner, &pid, deadline, whole);
                    if !ended && !whole {
                        todo.push_front(pid);
                        break;
                    }
                    // Not due takes no time to see.
                    whole = whole && self.now == now;
                    if ended {
                        self.turns.ended(&owner, &pid);
                    } else {
                        todo.push_back(pid.clone());
                    }
                }
                if big.as_ref() != Some(&pid) {
                    self.turns.reach(&owner, &pid);
                }
                if self.now >= deadline {
                    break;
                }
            }
            if !todo.is_empty() {
                ring.push_back((owner, todo));
            }
        }
        self.now = began + P;
    }
}

/// `hostile` owners, each with a copy that never ends, and `others` more projects always due;
/// a victim with a big copy, `own` small ones before and after it, all due once. Every wait of
/// the victim's stays within what the module docs say, whatever `others` is.
fn check_bounds(hostile: usize, others: usize, own: usize) {
    let mut sim = Sim::new();
    for h in 0..hostile {
        let owner = format!("h{h:02}");
        sim.add(&owner, &format!("{owner}-0big"), u64::MAX, true);
        for i in 0..others {
            sim.add(&owner, &format!("{owner}-{i:03}"), 4, true);
        }
    }
    let (big_work, small_work) = (2 * B, 3);
    let small: Vec<String> = (0..own).map(|i| format!("v{}-{i:03}", i % 2)).collect();
    small
        .iter()
        .for_each(|p| sim.add("v", p, small_work, false));
    sim.add("v", "v0-zbig", big_work, false);
    sim.projects.sort_by(|a, b| a.id.cmp(&b.id));

    let g = hostile as u64 + 1;
    let r = (g * (B + L)).div_ceil(W) * P;
    // What may be ahead of any of the victim's: all its small ones, and a turn to find the big.
    let ahead = own as u64 * small_work + B;
    let found = r * (4 + (4 * ahead).div_ceil(B));
    let wait = 2 * r + g.saturating_sub(K as u64).div_ceil(K as u64) * (H + P + r);
    let copy = 2 * big_work.div_ceil(B) * r;
    assert!(copy <= H, "too much for its time to say anything");
    let turn = B + L;
    while sim.now <= found + wait + copy + P {
        sim.round();
    }
    let what = format!("{hostile} hostile with {others} others, {own} own");
    let v = sim.times["v0-zbig"];
    let placed = v.placed.unwrap_or_else(|| panic!("{what}: no place"));
    let queued = v.queued.unwrap_or(placed);
    let copied = v.copied.unwrap_or_else(|| panic!("{what}: never done"));
    assert!(queued <= found + turn, "{what}: found at {queued}");
    assert!(
        placed - queued <= wait,
        "{what}: {} > {wait}",
        placed - queued
    );
    assert!(
        copied - placed <= copy + turn,
        "{what}: {} > {copy}",
        copied - placed
    );
    for p in &small {
        let copied = sim.times[p].copied;
        let copied = copied.unwrap_or_else(|| panic!("{what}: {p} never done"));
        assert!(copied <= found + turn, "{what}: {p} at {copied}");
    }
    assert!(sim.turns.owed.is_empty());
}

#[test]
fn delays_stay_within_bounds_whatever_anyone_elses_or_ones_own_number_of_projects() {
    for hostile in [0, 3, 4, 9, 17] {
        for others in [0, 5, 200] {
            for own in [0, 5, 200] {
                check_bounds(hostile, others, own);
            }
        }
    }
}

/// An owner whose big copy holds its place for days still gets every small one copied, a turn
/// in two: none is passed over for sorting before or after it.
#[test]
fn a_held_place_starves_none_of_its_owners_small_projects() {
    let mut sim = Sim::new();
    sim.add("v", "v5-big", u64::MAX, true);
    let small: Vec<String> = [0, 1, 2, 3, 4, 6, 7, 8, 9].map(|i| format!("v{i}")).into();
    small.iter().for_each(|p| sim.add("v", p, 4, true));
    // One turn a round: the others are gone round again and again, always due.
    sim.projects.sort_by(|a, b| a.id.cmp(&b.id));
    let r = P;
    while sim.now <= r * (4 + 4 * (9 * 4 + B) / B) {
        sim.round();
    }
    for p in &small {
        assert!(sim.times[p].copied.is_some(), "{p} never copied");
    }
    assert_eq!(sim.turns.half_done(), 1);
}
