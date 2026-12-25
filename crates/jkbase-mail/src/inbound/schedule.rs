//! Which spooled copy goes next: the dispatcher's in-memory queue, with no I/O.
//!
//! Every tenant is hostile, so the schedule is built so that one can't delay another's mail:
//! - **A tenant holds at most [`PER_TENANT`] of the [`CONCURRENCY`] slots**, however many projects
//!   it has (a copy with no recorded tenant stands for its project alone).
//! - **Least slot time first.** A free slot goes to the tenant that has held slots least: the
//!   seconds its tries held them, decaying by half every [`USAGE_HALF_LIFE`], plus what it holds
//!   now. Counting turns instead let tenants whose apps answer slowly but fine (no rest earned)
//!   take four releases in five from one whose app answers at once. Ties go to the tenant served
//!   longest ago; within a tenant, its project served longest ago, then that project's
//!   earliest-due copy. Never spool order: `in_id`s are random, so spool order is a lottery a
//!   flood of mail always wins.
//! - **A tenant rests after a try that held its slot and came to nothing** (the app deferred,
//!   hung or timed out), as long as the try took: the tenant, not the project, so spreading
//!   mail over many projects that hang doesn't dodge it. A tenant whose apps hang gets its
//!   slots at most half the time, and everyone else the rest. The cost: a sender who mails one
//!   project something its app is slow on rests the tenant's other projects too (at most
//!   [`REST_MAX`] a try, the tenant still running half the time): a delay, never a loss.
//! - **The server gate.** A fast "can't reach the server" is the server's trouble, not one
//!   copy's: nothing new starts for [`GATE_BASE`] (doubling to [`GATE_MAX`]), then one probe
//!   at a time until the server answers. An outage costs one body read per wait, never a spin.
//!   The tenant whose try tripped it rests [`SERVER_REST`], so a tenant that could make the
//!   server fail fast (only a server bug could) trips the gate at most once a minute.
//!
//! The bound: one tenant alone can't hold a slot another needs (it never has more than 2 of 8).
//! When tenants whose tries take long fill every slot, a tenant whose tries are quick has used
//! less and starts at the next release, and keeps its 2 slots while its burst lasts; the 8 slots
//! release at least 8 times per [`super::policy::DELIVER_TIMEOUT`]. A tenant new to the schedule
//! has used nothing and may go first once; then its slot time counts. Each such tenant needs a
//! verified mail domain of its own. The cost of a fair share is the other way round: a tenant
//! that has held its two slots a long while (a slow app, a big burst) goes behind tenants that
//! have used less, for up to about one [`USAGE_HALF_LIFE`] while they keep it busy.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use tokio::time::Instant;

/// Copies handed over at once, across every tenant. Each holds its message in memory and one of
/// the server's deliver slots: at most `jkbase-control`'s `DELIVER_CONCURRENCY` (tested), so the
/// server's slots never decide who goes next; this schedule does.
pub const CONCURRENCY: usize = 8;
/// Of those, at most this many for one tenant.
pub const PER_TENANT: usize = 2;
/// A try that held its slot less than this costs nothing: no rest.
const REST_MIN: Duration = Duration::from_secs(1);
/// Longest rest for a slow try (a try is cut at the client's timeout anyway).
const REST_MAX: Duration = Duration::from_secs(120);
/// After a fault on our side (spool unreadable, a panic): the tenant waits this long, so a
/// fault that repeats can't spin.
pub const FAULT_REST: Duration = Duration::from_secs(60);
/// After the tenant's try tripped the server gate.
pub const SERVER_REST: Duration = Duration::from_secs(60);
/// A "server unavailable" that came back sooner than this was the server's (refused, `5xx`); a
/// slower one was a hang, which the app may have caused: that one rests the tenant only.
pub const FAST_FAIL: Duration = Duration::from_secs(10);
/// The server gate's first wait, doubling per failed probe to [`GATE_MAX`].
pub const GATE_BASE: Duration = Duration::from_secs(5);
pub const GATE_MAX: Duration = Duration::from_secs(60);
/// Slot time a tenant used halves over this: long enough that a burst of slow tries keeps
/// counting against it for minutes, short enough that a busy hour is soon forgiven.
pub const USAGE_HALF_LIFE: Duration = Duration::from_secs(300);
/// Below this (slot-seconds) a tenant's usage is forgotten.
const USAGE_FORGET: f64 = 0.01;

/// How many copies may be in flight. The app's are the default; mailboxes' copies have a schedule
/// of their own ([`super::mailbox::dispatch`]).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub slots: usize,
    pub per_tenant: usize,
    /// Of one [`CopyKey::project`].
    pub per_project: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            slots: CONCURRENCY,
            per_tenant: PER_TENANT,
            per_project: PER_TENANT,
        }
    }
}

/// One copy: message, project, recipient.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CopyKey {
    pub in_id: String,
    pub project: String,
    pub recipient: String,
}

/// The fairness unit of a copy: its tenant, or its project when none was recorded.
pub fn unit_of(project: &str, tenant: &str) -> String {
    if tenant.is_empty() {
        format!("p:{project}")
    } else {
        format!("t:{tenant}")
    }
}

/// A copy taken off the queue to be tried.
#[derive(Debug, Clone)]
pub struct Claim {
    pub key: CopyKey,
    pub unit: String,
    /// Its due time when queued: what it goes back with if the try comes to nothing.
    pub at: u64,
    /// When it took its slot: the slot time its tenant is charged.
    pub started: Instant,
}

/// What a try said about the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server {
    /// It answered (anything but "unavailable"): the gate opens.
    Answered,
    /// Fast "unavailable": the gate closes (or, for the probe, stays closed longer).
    Down,
    /// Not asked, or a slow failure: no news.
    Silent,
}

/// How a claimed copy came out.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// `Some(at)`: back in the queue, due at `at`. `None`: settled, or gone from the spool.
    pub requeue: Option<u64>,
    /// The message is gone: its other queued copies go too.
    pub drop_message: bool,
    /// The tenant starts nothing new for this long.
    pub rest: Duration,
    pub server: Server,
}

impl Outcome {
    pub fn settled(server: Server) -> Self {
        Self {
            requeue: None,
            drop_message: false,
            rest: Duration::ZERO,
            server,
        }
    }
    pub fn requeue(at: u64, rest: Duration, server: Server) -> Self {
        Self {
            requeue: Some(at),
            drop_message: false,
            rest,
            server,
        }
    }
    pub fn dropped() -> Self {
        Self {
            drop_message: true,
            ..Self::settled(Server::Silent)
        }
    }
}

/// The rest a try that held its slot `held` earns.
pub fn rest_for(held: Duration) -> Duration {
    if held < REST_MIN {
        Duration::ZERO
    } else {
        held.min(REST_MAX)
    }
}

/// A project's idle copies, earliest due first.
#[derive(Default)]
struct Queue {
    unit: String,
    due: BTreeSet<(u64, String, String)>,
    at: HashMap<(String, String), u64>,
}

#[derive(Default)]
struct Gate {
    /// Failed probes in a row; 0 is open.
    strikes: u32,
    until: Option<Instant>,
    probe: Option<CopyKey>,
}

/// A tenant's decaying slot time: `secs` as of `at`.
#[derive(Clone, Copy)]
struct Usage {
    secs: f64,
    at: Instant,
}

impl Usage {
    fn at(&self, now: Instant) -> f64 {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.secs * 0.5f64.powf(dt / USAGE_HALF_LIFE.as_secs_f64())
    }
}

#[derive(Default)]
pub struct Schedule {
    limits: Limits,
    queues: HashMap<String, Queue>,
    /// Copy in flight → its tenant and when it started.
    pub(super) flight: HashMap<CopyKey, (String, Instant)>,
    pub(super) per_unit: HashMap<String, usize>,
    /// Tenant → it starts nothing new before then.
    rest: HashMap<String, Instant>,
    gate: Gate,
    /// Unit / project → the turn it was last served on (absent: never, first in line).
    served_unit: HashMap<String, u64>,
    served_project: HashMap<String, u64>,
    turn: u64,
    /// Tenant → slot time used by settled tries.
    usage: HashMap<String, Usage>,
}

impl Schedule {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// Queue a copy that is neither queued nor in flight; one that is stays as it is.
    pub fn add_missing(&mut self, key: CopyKey, unit: String, at: u64) {
        let id = (key.in_id.clone(), key.recipient.clone());
        let queued = self.queues.get(&key.project);
        let queued = queued.is_some_and(|q| q.at.contains_key(&id));
        if !queued && !self.flight.contains_key(&key) {
            self.insert(key, unit, at);
        }
    }

    /// Whatever is queued for later than `latest`, by a clock that was wrong, is due at `now`.
    pub fn mend(&mut self, latest: u64, now: u64) {
        for q in self.queues.values_mut() {
            while let Some(last) = q.due.last().filter(|d| d.0 > latest).cloned() {
                q.due.remove(&last);
                let (_, in_id, recipient) = last;
                q.at.insert((in_id.clone(), recipient.clone()), now);
                q.due.insert((now, in_id, recipient));
            }
        }
    }

    /// Replace the queue with a fresh read of the spool, leaving out what's in flight. A copy
    /// settled since that read may come back stale: its try re-reads it first.
    pub fn rebuild(&mut self, copies: Vec<(CopyKey, String, u64)>, now: Instant) {
        self.queues.clear();
        for (key, unit, at) in copies {
            if !self.flight.contains_key(&key) {
                self.insert(key, unit, at);
            }
        }
        self.forget(now);
    }

    /// Drop what is remembered of tenants and projects with nothing queued or in flight.
    pub fn forget(&mut self, now: Instant) {
        self.rest.retain(|_, t| *t > now);
        let projects: HashSet<&str> = self
            .queues
            .keys()
            .map(String::as_str)
            .chain(self.flight.keys().map(|k| k.project.as_str()))
            .collect();
        let units: HashSet<&str> = self
            .queues
            .values()
            .map(|q| q.unit.as_str())
            .chain(self.per_unit.keys().map(String::as_str))
            .collect();
        self.served_project
            .retain(|p, _| projects.contains(p.as_str()));
        self.served_unit.retain(|u, _| units.contains(u.as_str()));
        self.usage
            .retain(|u, use_| units.contains(u.as_str()) || use_.at(now) >= USAGE_FORGET);
    }

    /// A tenant's slot time as of `now`: settled tries, decayed, plus what it holds now.
    fn load(&self, unit: &str, now: Instant) -> f64 {
        let settled = self.usage.get(unit).map_or(0.0, |u| u.at(now));
        let holding: f64 = self
            .flight
            .values()
            .filter(|(u, _)| u == unit)
            .map(|(_, t)| now.saturating_duration_since(*t).as_secs_f64())
            .sum();
        settled + holding
    }

    fn insert(&mut self, key: CopyKey, unit: String, at: u64) {
        let q = self.queues.entry(key.project).or_default();
        q.unit = unit;
        let id = (key.in_id, key.recipient);
        if let Some(old) = q.at.insert(id.clone(), at) {
            q.due.remove(&(old, id.0.clone(), id.1.clone()));
        }
        q.due.insert((at, id.0, id.1));
    }

    /// Take the next copy to try, if a slot, its tenant, its project and the gate allow one now.
    pub fn pick(&mut self, now: Instant, now_unix: u64) -> Option<Claim> {
        if self.flight.len() >= self.limits.slots {
            return None;
        }
        let gated = self.gate.strikes > 0;
        if gated && (self.gate.until.is_some_and(|t| t > now) || self.gate.probe.is_some()) {
            return None;
        }
        let (_, _, project) = self
            .queues
            .iter()
            .filter(|(p, q)| {
                q.due.first().is_some_and(|h| h.0 <= now_unix)
                    && self.rest.get(&q.unit).is_none_or(|t| *t <= now)
                    && self.per_unit.get(&q.unit).copied().unwrap_or(0) < self.limits.per_tenant
                    && self.flight.keys().filter(|k| k.project == **p).count()
                        < self.limits.per_project
            })
            .map(|(p, q)| {
                (
                    self.load(&q.unit, now),
                    self.served_unit.get(&q.unit).copied().unwrap_or(0),
                    self.served_project.get(p).copied().unwrap_or(0),
                    p,
                )
            })
            .min_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| (a.1, a.2, a.3).cmp(&(b.1, b.2, b.3)))
            })
            .map(|(_, u, pr, p)| (u, pr, p))?;
        let project = project.clone();
        let q = self.queues.get_mut(&project).expect("picked from the map");
        let (at, in_id, recipient) = q.due.pop_first().expect("has a head");
        q.at.remove(&(in_id.clone(), recipient.clone()));
        let unit = q.unit.clone();
        if q.due.is_empty() {
            self.queues.remove(&project);
        }
        self.turn += 1;
        self.served_unit.insert(unit.clone(), self.turn);
        self.served_project.insert(project.clone(), self.turn);
        let key = CopyKey {
            in_id,
            project,
            recipient,
        };
        self.flight.insert(key.clone(), (unit.clone(), now));
        *self.per_unit.entry(unit.clone()).or_default() += 1;
        if gated {
            self.gate.probe = Some(key.clone());
        }
        Some(Claim {
            key,
            unit,
            at,
            started: now,
        })
    }

    /// A claimed copy is done with its slot.
    pub fn finish(&mut self, claim: &Claim, out: Outcome, now: Instant) {
        let key = &claim.key;
        if self.flight.remove(key).is_none() {
            return;
        }
        // Charged whatever the outcome: a slow success holds a slot as long as a slow failure.
        let held = now.saturating_duration_since(claim.started).as_secs_f64();
        let used = self.usage.get(&claim.unit).map_or(0.0, |u| u.at(now)) + held;
        self.usage.insert(
            claim.unit.clone(),
            Usage {
                secs: used,
                at: now,
            },
        );
        if let Some(n) = self.per_unit.get_mut(&claim.unit) {
            *n -= 1;
            if *n == 0 {
                self.per_unit.remove(&claim.unit);
            }
        }
        let was_probe = self.gate.probe.as_ref() == Some(key);
        if was_probe {
            self.gate.probe = None;
        }
        match out.server {
            Server::Answered => self.gate = Gate::default(),
            // A copy that was already in flight when the gate closed is no new evidence.
            Server::Down if self.gate.strikes == 0 || was_probe => {
                self.gate.strikes = self.gate.strikes.saturating_add(1);
                let wait = GATE_BASE.saturating_mul(1 << (self.gate.strikes - 1).min(8));
                self.gate.until = Some(now + wait.min(GATE_MAX));
            }
            Server::Down | Server::Silent => {}
        }
        if !out.rest.is_zero() {
            let t = now + out.rest;
            let r = self.rest.entry(claim.unit.clone()).or_insert(t);
            *r = (*r).max(t);
        }
        if out.drop_message {
            for q in self.queues.values_mut() {
                q.due.retain(|(_, id, _)| *id != key.in_id);
                q.at.retain(|(id, _), _| *id != key.in_id);
            }
            self.queues.retain(|_, q| !q.due.is_empty());
        }
        if let Some(at) = out.requeue {
            self.insert(key.clone(), claim.unit.clone(), at);
        }
    }

    /// The earliest moment after `now` that a queued copy could start (due, rested, gate open);
    /// slots and tenants that are full free up on a settle instead.
    pub fn next_start(&self, now: Instant, now_unix: u64) -> Option<Instant> {
        let gate = self.gate.until.filter(|_| self.gate.strikes > 0);
        self.queues
            .values()
            .filter_map(|q| {
                let head = q.due.first()?.0;
                let mut t = now + Duration::from_secs(head.saturating_sub(now_unix));
                t = t.max(self.rest.get(&q.unit).copied().unwrap_or(t));
                Some(gate.map_or(t, |g| t.max(g)))
            })
            .filter(|t| *t > now)
            .min()
    }

    pub fn queued(&self) -> usize {
        self.queues.values().map(|q| q.due.len()).sum()
    }
}

#[cfg(test)]
#[path = "schedule_tests.rs"]
mod tests;
