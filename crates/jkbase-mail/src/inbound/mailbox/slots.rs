//! Which mailbox's copy goes next: the dispatcher's in-memory queue, with no I/O.
//!
//! A mail VM is its tenant's, and may keep whatever is offered to it waiting until the try is cut. So
//! what a letter waits for must not be another VM's to hold:
//! - **A VM's first slot is its own**, one of [`FIRST`] that nobody gets a second of. As long as no
//!   more VMs than that are at it, a hanging one delays its own mail alone, not even that of its
//!   tenant's other projects.
//! - **Further slots** come from another pool, of [`EXTRA`]: they make a VM with much mail quicker,
//!   and who has them takes nobody's first. At most [`PER_VM`] slots for a VM, first included, and
//!   [`EXTRA_PER_TENANT`] further ones for a tenant's VMs together.
//! - **One message at a time for a mailbox.**
//! - **Least slot time first**, where slots are short: the tenant's, then the VM's, halving every
//!   [`USAGE_HALF_LIFE`]. Ties go to whoever was served longest ago. In a VM, the mailbox served
//!   longest ago.
//! - **A VM rests after a try that held its slot and came to nothing**, as long as that took: the VM,
//!   not its tenant.
//! - **The server gate**, as for apps ([`crate::inbound::schedule`]): a fast "can't reach the server"
//!   stops everything, then one probe at a time until the server answers. A probe that hasn't failed
//!   within [`FAST_FAIL`] has met a slow VM and no dead server, and opens the gate: hanging VMs would
//!   otherwise be probed one after the other while all mail waits.
//!
//! With more than [`FIRST`] VMs at it, a letter waits for a slot to come free. VMs that hang have the
//! most slot time and rest half of it, so theirs is not the next.
//!
//! A pick looks at each VM with mail once, and at the mailboxes of the one it takes.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use jkbase_common::mail_inbound::MailboxTarget;
use tokio::time::Instant;

use crate::inbound::schedule::{FAST_FAIL, GATE_BASE, GATE_MAX, Outcome, Server, USAGE_HALF_LIFE};

/// VMs that may have a letter on its way at once. The server has as many places, first and further,
/// or it would decide who goes next.
pub const FIRST: usize = 32;
/// Slots beyond a VM's first, for all of them together.
pub const EXTRA: usize = 6;
/// Of one VM, its first included.
pub const PER_VM: usize = 3;
/// Further slots of one tenant's VMs together.
pub const EXTRA_PER_TENANT: usize = 2;
/// Below this many slot-seconds, usage is forgotten.
const USAGE_FORGET: f64 = 0.01;

/// A copy taken off the queue to be tried.
#[derive(Debug, Clone)]
pub struct Claim {
    pub in_id: String,
    pub mailbox: MailboxTarget,
    /// Its due time when queued: what it goes back with if the try comes to nothing.
    pub at: u64,
    unit: String,
    started: Instant,
    /// In its VM's first slot, or a further one.
    pub first: bool,
}

/// What is remembered of a tenant or a VM.
#[derive(Default)]
struct Party {
    /// Slot-seconds of its settled tries, as of then.
    used: Option<(f64, Instant)>,
    /// It starts nothing new before then.
    rest: Option<Instant>,
    /// When it was last served; 0 is never.
    turn: u64,
}

impl Party {
    fn used(&self, now: Instant) -> f64 {
        self.used.map_or(0.0, |(secs, at)| {
            let dt = now.saturating_duration_since(at).as_secs_f64();
            secs * 0.5f64.powf(dt / USAGE_HALF_LIFE.as_secs_f64())
        })
    }

    fn rests(&self, now: Instant) -> bool {
        self.rest.is_some_and(|t| t > now)
    }

    fn charge(&mut self, held: Duration, now: Instant) {
        self.used = Some((self.used(now) + held.as_secs_f64(), now));
    }

    fn rest_until(&mut self, t: Instant) {
        self.rest = self.rest.max(Some(t));
    }

    fn worth_keeping(&self, now: Instant) -> bool {
        self.rests(now) || self.used(now) >= USAGE_FORGET
    }
}

/// A mailbox's copies.
#[derive(Default)]
struct Queue {
    /// Those not in flight, earliest due first.
    due: BTreeSet<(u64, String)>,
    at: HashMap<String, u64>,
    /// In flight.
    out: Option<String>,
    turn: u64,
    /// As it stands in [`Vm::heads`].
    listed: Option<u64>,
}

#[derive(Default)]
struct Vm {
    /// Its tenant.
    unit: String,
    party: Party,
    queues: HashMap<String, Queue>,
    /// The mailboxes with nothing in flight, by when their first copy is due.
    heads: BTreeSet<(u64, String)>,
}

impl Vm {
    /// Change a mailbox's queue, and keep `heads` true to it.
    fn change<T>(&mut self, mailbox: &str, f: impl FnOnce(&mut Queue) -> T) -> T {
        let q = self.queues.entry(mailbox.to_string()).or_default();
        let out = f(q);
        let head = q.due.first().map(|d| d.0).filter(|_| q.out.is_none());
        if head != q.listed {
            if let Some(old) = q.listed {
                self.heads.remove(&(old, mailbox.to_string()));
            }
            if let Some(new) = head {
                self.heads.insert((new, mailbox.to_string()));
            }
            q.listed = head;
        }
        out
    }

    fn due(&self, now_unix: u64) -> bool {
        self.heads.first().is_some_and(|h| h.0 <= now_unix)
    }

    /// Of the mailboxes with a copy due, the one served longest ago.
    fn next_mailbox(&self, now_unix: u64) -> Option<String> {
        let due = self.heads.iter().take_while(|h| h.0 <= now_unix);
        due.min_by_key(|h| (self.queues.get(&h.1).map_or(0, |q| q.turn), h.0))
            .map(|h| h.1.clone())
    }
}

/// A copy in flight, by its mailbox.
struct Flight {
    unit: String,
    first: bool,
    started: Instant,
}

/// What somebody has in flight.
#[derive(Default, Clone, Copy)]
struct Holds {
    secs: f64,
    first: usize,
    extra: usize,
}

impl Holds {
    fn add(&mut self, f: &Flight, now: Instant) {
        self.secs += now.saturating_duration_since(f.started).as_secs_f64();
        *(if f.first {
            &mut self.first
        } else {
            &mut self.extra
        }) += 1;
    }
}

#[derive(Default)]
struct Gate {
    /// Failed probes in a row; 0 is open.
    strikes: u32,
    until: Option<Instant>,
    probe: Option<(MailboxTarget, Instant)>,
}

impl Gate {
    /// When the next copy may start, if not at once.
    fn opens(&self) -> Option<Instant> {
        match &self.probe {
            _ if self.strikes == 0 => None,
            Some((_, began)) => Some(*began + FAST_FAIL),
            None => self.until,
        }
    }
}

#[derive(Default)]
pub struct Slots {
    vms: HashMap<String, Vm>,
    tenants: HashMap<String, Party>,
    flight: HashMap<MailboxTarget, Flight>,
    gate: Gate,
    turn: u64,
}

impl Slots {
    /// Queue a copy that is neither queued nor in flight; one that is stays as it is.
    pub fn add_missing(&mut self, in_id: &str, mailbox: &MailboxTarget, unit: String, at: u64) {
        let vm = self.vms.entry(mailbox.mbx_id.clone()).or_default();
        vm.unit = unit;
        vm.change(&mailbox.mailbox_id, |q| {
            if q.out.as_deref() != Some(in_id) && !q.at.contains_key(in_id) {
                q.at.insert(in_id.to_string(), at);
                q.due.insert((at, in_id.to_string()));
            }
        });
    }

    /// Whatever is queued for later than `latest`, by a clock that was wrong, is due at `now`.
    pub fn mend(&mut self, latest: u64, now: u64) {
        for vm in self.vms.values_mut() {
            let mailboxes: Vec<String> = vm.queues.keys().cloned().collect();
            for m in mailboxes {
                vm.change(&m, |q| {
                    while let Some(last) = q.due.last().filter(|d| d.0 > latest).cloned() {
                        q.due.remove(&last);
                        q.at.insert(last.1.clone(), now);
                        q.due.insert((now, last.1));
                    }
                });
            }
        }
    }

    /// Drop what is remembered of those with nothing queued or in flight.
    pub fn forget(&mut self, now: Instant) {
        self.vms.retain(|_, vm| {
            vm.queues
                .retain(|_, q| !q.due.is_empty() || q.out.is_some());
            !vm.queues.is_empty() || vm.party.worth_keeping(now)
        });
        let units: BTreeSet<&str> = self.vms.values().map(|v| v.unit.as_str()).collect();
        self.tenants
            .retain(|u, p| units.contains(u.as_str()) || p.worth_keeping(now));
    }

    /// Take the next copy to try, if there is one that may start now.
    pub fn pick(&mut self, now: Instant, now_unix: u64) -> Option<Claim> {
        if self.gate.opens().is_some_and(|t| t > now) {
            return None;
        }
        if self.gate.probe.is_some() {
            self.gate = Gate::default();
        }
        let (mut vms, mut tenants) = (HashMap::new(), HashMap::new());
        let mut all = Holds::default();
        for (to, f) in &self.flight {
            all.add(f, now);
            let of_vm: &mut Holds = vms.entry(to.mbx_id.as_str()).or_default();
            of_vm.add(f, now);
            let of_tenant: &mut Holds = tenants.entry(f.unit.as_str()).or_default();
            of_tenant.add(f, now);
        }
        let candidates = self.vms.iter().filter_map(|(id, vm)| {
            let tenant = self.tenants.get(&vm.unit);
            if !vm.due(now_unix) || vm.party.rests(now) || tenant.is_some_and(|t| t.rests(now)) {
                return None;
            }
            let of_vm = vms.get(id.as_str()).copied().unwrap_or_default();
            let of_tenant = tenants.get(vm.unit.as_str()).copied().unwrap_or_default();
            let first = of_vm.first == 0;
            let free = match first {
                true => all.first < FIRST,
                false => all.extra < EXTRA && of_tenant.extra < EXTRA_PER_TENANT,
            };
            if !free || of_vm.first + of_vm.extra >= PER_VM {
                return None;
            }
            let load = [
                tenant.map_or(0.0, |t| t.used(now)) + of_tenant.secs,
                vm.party.used(now) + of_vm.secs,
            ];
            let turns = (tenant.map_or(0, |t| t.turn), vm.party.turn);
            Some((load, turns, id, first))
        });
        let (_, _, id, first) = candidates.min_by(|a, b| {
            a.0[0]
                .total_cmp(&b.0[0])
                .then(a.1.0.cmp(&b.1.0))
                .then(a.0[1].total_cmp(&b.0[1]))
                .then_with(|| (a.1.1, a.2).cmp(&(b.1.1, b.2)))
        })?;
        let mailbox = MailboxTarget {
            mbx_id: id.clone(),
            mailbox_id: self.vms[id].next_mailbox(now_unix)?,
        };
        Some(self.take(mailbox, first, now))
    }

    fn take(&mut self, mailbox: MailboxTarget, first: bool, now: Instant) -> Claim {
        self.turn += 1;
        let turn = self.turn;
        let vm = self.vms.get_mut(&mailbox.mbx_id).expect("picked from it");
        vm.party.turn = turn;
        let unit = vm.unit.clone();
        let (at, in_id) = vm.change(&mailbox.mailbox_id, |q| {
            let (at, in_id) = q.due.pop_first().expect("has one due");
            q.at.remove(&in_id);
            q.out = Some(in_id.clone());
            q.turn = turn;
            (at, in_id)
        });
        self.tenants.entry(unit.clone()).or_default().turn = turn;
        let flight = Flight {
            unit: unit.clone(),
            first,
            started: now,
        };
        self.flight.insert(mailbox.clone(), flight);
        if self.gate.strikes > 0 {
            self.gate.probe = Some((mailbox.clone(), now));
        }
        Claim {
            in_id,
            mailbox,
            at,
            unit,
            started: now,
            first,
        }
    }

    /// A claimed copy is done with its slot.
    pub fn finish(&mut self, claim: &Claim, out: Outcome, now: Instant) {
        if self.flight.remove(&claim.mailbox).is_none() {
            return;
        }
        let vm = self.vms.entry(claim.mailbox.mbx_id.clone()).or_default();
        let tenant = self.tenants.entry(claim.unit.clone()).or_default();
        vm.change(&claim.mailbox.mailbox_id, |q| {
            q.out = None;
            if let Some(at) = out.requeue {
                q.at.insert(claim.in_id.clone(), at);
                q.due.insert((at, claim.in_id.clone()));
            }
        });
        // Whatever the outcome: a slow success holds a slot as long as a slow failure.
        let held = now.saturating_duration_since(claim.started);
        vm.party.charge(held, now);
        tenant.charge(held, now);
        if !out.rest.is_zero() {
            // Who makes the server fail fast, which takes a fault of the server's, shuts the gate for
            // all: the tenant rests, or it could go on with its next VM.
            let who = match out.server {
                Server::Down => tenant,
                _ => &mut vm.party,
            };
            who.rest_until(now + out.rest);
        }
        let probe = &mut self.gate.probe;
        let was_probe = probe.as_ref().is_some_and(|(m, _)| *m == claim.mailbox);
        if was_probe {
            *probe = None;
        }
        match out.server {
            Server::Answered => self.gate = Gate::default(),
            // One that was in flight when the gate closed is no new evidence.
            Server::Down if self.gate.strikes == 0 || was_probe => {
                self.gate.strikes = self.gate.strikes.saturating_add(1);
                let wait = GATE_BASE.saturating_mul(1 << (self.gate.strikes - 1).min(8));
                self.gate.until = Some(now + wait.min(GATE_MAX));
            }
            Server::Down | Server::Silent => {}
        }
    }

    /// The earliest moment after `now` that a queued copy could start (due, rested, gate open);
    /// slots free up on a finish instead.
    pub fn next_start(&self, now: Instant, now_unix: u64) -> Option<Instant> {
        let gate = self.gate.opens();
        let starts = self.vms.values().filter_map(|vm| {
            let due = vm.heads.first()?.0.saturating_sub(now_unix);
            let tenant = self.tenants.get(&vm.unit).and_then(|t| t.rest);
            let after = [vm.party.rest, tenant, gate].into_iter().flatten();
            Some(after.fold(now + Duration::from_secs(due), Instant::max))
        });
        starts.filter(|t| *t > now).min()
    }

    pub fn idle(&self) -> bool {
        self.flight.is_empty()
    }
}

#[cfg(test)]
#[path = "slots_tests.rs"]
mod tests;
