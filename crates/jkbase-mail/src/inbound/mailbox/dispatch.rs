//! After the `250` for a mailbox: report the message to the server, then offer its copies until the
//! server lets go of each ([`super::offer`]: one try, and what ends a copy;
//! docs/managed-mailboxes-design.md §5.4).
//!
//! Apart from the apps' dispatcher ([`crate::inbound::dispatch`]), with slots, fairness and a server
//! gate of its own ([`Slots`]): mail servers that hang, or a fault in the server's part for
//! mailboxes, hold up no app's mail, and a hanging one not another's.
//!
//! What is spooled is known in memory: read whole at the start, then told by each accept. A rescan
//! every [`RESCAN`] adds what is missing, and nothing should be, and mends due times that a wrong
//! clock left.
//!
//! Reports don't wait for slots, as a message the server has no record of can't be shown to
//! anybody as held. A message's copies are queued once it is reported.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jkbase_common::mail_inbound::{AcceptedRecipient, AcceptedReport};
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::accepted_recipients;
use super::slots::{Claim, Slots};
use super::spool::{MailboxEnvelope, MailboxSpool};
use crate::inbound::policy::InboundPolicy;
use crate::inbound::schedule::{FAULT_REST, Outcome, Server, unit_of};
use crate::now_unix;
use crate::policy::PolicyError;

/// How often a copy that the server set aside is asked about, and one whose message is lost. No due
/// time is further ahead than this.
pub const SELDOM: u64 = 4 * 3600;
pub const RESCAN: Duration = Duration::from_secs(600);
/// After a failure the spool is opened again after this, and as often as it takes.
const REOPEN: Duration = Duration::from_secs(30);
/// A report that got no answer is tried again after this, doubling to five minutes; a refused one,
/// which no answer explains, to an hour.
const REPORT_RETRY: Duration = Duration::from_secs(30);
/// So many reports in a row without an answer: it's the server, or our disk, so the rest wait too.
const REPORTS_DOWN: u32 = 3;

/// Clones share one dispatcher.
#[derive(Clone)]
pub struct MailboxDispatcher {
    pub(super) inner: Arc<Inner>,
}

pub(super) struct Inner {
    pub spool: Arc<MailboxSpool>,
    pub policy: Arc<dyn InboundPolicy>,
    /// A slot is free, or a copy was queued.
    kick: Notify,
    /// Something to report.
    report: Notify,
    settled: Notify,
    slots: Mutex<Slots>,
    tasks: Mutex<JoinSet<()>>,
    reports: Mutex<HashMap<String, Report>>,
}

/// A message to report.
#[derive(Clone, Copy)]
struct Report {
    next: Instant,
    tries: u32,
}

/// How a report went.
enum Reported {
    /// The server has it, or it's gone from the spool.
    Done,
    /// No answer, or the spool failed.
    Unanswered,
    Refused,
}

/// A copy's hold on its slot, handed back however the try ends.
struct Slot {
    inner: Arc<Inner>,
    claim: Claim,
    outcome: Option<Outcome>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let out = self.outcome.take().unwrap_or_else(|| {
            // Cut on stop, or panicked: the copy is spooled as it was.
            let rest = match std::thread::panicking() {
                true => FAULT_REST,
                false => Duration::ZERO,
            };
            Outcome::requeue(self.claim.at, rest, Server::Silent)
        });
        lock(&self.inner.slots).finish(&self.claim, out, Instant::now());
        self.inner.settled.notify_waiters();
        self.inner.kick.notify_one();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// When a stored due time is due. One further ahead than any we set is from a clock that was wrong.
fn due(at: u64, now: u64) -> u64 {
    if at > now + SELDOM + 60 { now } else { at }
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

impl MailboxDispatcher {
    pub fn new(spool: Arc<MailboxSpool>, policy: Arc<dyn InboundPolicy>) -> Self {
        Self {
            inner: Arc::new(Inner {
                spool,
                policy,
                kick: Notify::new(),
                report: Notify::new(),
                settled: Notify::new(),
                slots: Mutex::default(),
                tasks: Mutex::new(JoinSet::new()),
                reports: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Until `stop`; what is in flight is then cut, and stays spooled.
    pub async fn run(self, stop: watch::Receiver<bool>) {
        let (mut a, mut b, mut c) = (stop.clone(), stop.clone(), stop);
        tokio::join!(
            async {
                tokio::select! { _ = self.watch_spool() => {}, _ = stopped(&mut a) => {} }
            },
            async {
                tokio::select! { _ = self.report_all() => {}, _ = stopped(&mut b) => {} }
            },
            async {
                tokio::select! { _ = self.deliver_all() => {}, _ = stopped(&mut c) => {} }
            },
        );
        let mut tasks = std::mem::take(&mut *lock(&self.inner.tasks));
        tasks.shutdown().await;
    }

    async fn watch_spool(&self) {
        loop {
            self.rescan().await;
            let next = Instant::now() + RESCAN;
            loop {
                self.take_fresh();
                if !self.inner.spool.takes_mail() {
                    tokio::time::sleep(REOPEN).await;
                    break;
                }
                tokio::select! {
                    _ = self.inner.spool.arrived.notified() => {}
                    _ = tokio::time::sleep_until(next) => break,
                }
            }
        }
    }

    async fn report_all(&self) {
        loop {
            let next = self.report_pass().await;
            tokio::select! {
                _ = self.inner.report.notified() => {}
                _ = sleep_until(next) => {}
            }
        }
    }

    async fn deliver_all(&self) {
        loop {
            let (_, next) = self.fill();
            tokio::select! {
                _ = self.inner.kick.notified() => {}
                _ = sleep_until(next) => {}
            }
        }
    }

    /// Report and try all that is due, wait for it, again, until nothing is. For tests and tools.
    /// Returns the earliest unix time a copy could be tried.
    pub async fn settle(&self) -> Option<u64> {
        self.rescan().await;
        loop {
            self.take_fresh();
            self.report_pass().await;
            let (started, next) = self.fill();
            self.idle().await;
            if started == 0 {
                let now = Instant::now();
                return next.map(|t| now_unix() + t.saturating_duration_since(now).as_secs());
            }
        }
    }

    async fn idle(&self) {
        loop {
            let settled = self.inner.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if lock(&self.inner.slots).idle() {
                return;
            }
            settled.await;
        }
    }

    /// Add what is spooled and not known here.
    async fn rescan(&self) {
        self.inner.spool.recover().await;
        if !self.inner.spool.takes_mail() {
            // It may hold a message that got no `250` and is yet to be removed.
            return;
        }
        {
            let mut slots = lock(&self.inner.slots);
            slots.forget(Instant::now());
            let now = now_unix();
            slots.mend(now + SELDOM + 60, now);
        }
        let all = match self.inner.spool.all().await {
            Ok(a) => a,
            Err(e) => {
                tracing::error!(error = %e, "mailbox dispatch: reading the spool failed");
                return;
            }
        };
        for env in &all {
            if env.reported {
                self.queue(env);
            } else {
                self.to_report(&env.in_id);
            }
        }
    }

    fn take_fresh(&self) {
        for id in self.inner.spool.take_fresh() {
            self.to_report(&id);
        }
    }

    fn to_report(&self, in_id: &str) {
        lock(&self.inner.reports)
            .entry(in_id.to_string())
            .or_insert(Report {
                next: Instant::now(),
                tries: 0,
            });
        self.inner.report.notify_one();
    }

    /// Queue the copies of a reported message.
    fn queue(&self, env: &MailboxEnvelope) {
        let now = now_unix();
        let mut slots = lock(&self.inner.slots);
        for c in &env.copies {
            let unit = unit_of(&c.mailbox.mbx_id, &c.tenant);
            let at = due(c.next_attempt_unix, now);
            slots.add_missing(&env.in_id, &c.mailbox, unit, at);
        }
        drop(slots);
        self.inner.kick.notify_one();
    }

    /// Report what is due, longest waiting first. Returns when the next is.
    async fn report_pass(&self) -> Option<Instant> {
        let mut unanswered = 0;
        loop {
            if !self.inner.spool.takes_mail() {
                // What the server says couldn't be noted.
                return Some(Instant::now() + REPORT_RETRY);
            }
            let first = {
                let reports = lock(&self.inner.reports);
                let first = reports.iter().min_by_key(|(_, r)| r.next);
                first.map(|(id, r)| (id.clone(), *r))
            };
            let (id, r) = first?;
            if r.next > Instant::now() {
                return Some(r.next);
            }
            let max = match self.report(&id).await {
                Reported::Done => {
                    lock(&self.inner.reports).remove(&id);
                    unanswered = 0;
                    continue;
                }
                Reported::Unanswered => {
                    unanswered += 1;
                    Duration::from_secs(300)
                }
                Reported::Refused => {
                    unanswered = 0;
                    Duration::from_secs(3600)
                }
            };
            let wait = REPORT_RETRY.saturating_mul(1 << r.tries.min(8)).min(max);
            let next = Instant::now() + wait;
            let tries = r.tries.saturating_add(1);
            lock(&self.inner.reports).insert(id, Report { next, tries });
            if unanswered >= REPORTS_DOWN {
                return Some(Instant::now() + REPORT_RETRY);
            }
        }
    }

    async fn report(&self, in_id: &str) -> Reported {
        let spool = &self.inner.spool;
        let mut env = match spool.get(in_id).await {
            Ok(Some(e)) => e,
            Ok(None) => return Reported::Done,
            Err(e) => {
                tracing::error!(%in_id, error = %e, "inbound: mailbox envelope unreadable");
                return Reported::Unanswered;
            }
        };
        if !env.reported {
            let recipients: Vec<AcceptedRecipient> = accepted_recipients(&env.copies);
            let report = AcceptedReport {
                in_id: env.in_id.clone(),
                envelope_from: env.envelope_from.clone(),
                remote_ip: env.remote_ip.clone(),
                size: env.size,
                recipients,
                received_unix: env.received_unix,
            };
            match self.inner.policy.accepted(&report).await {
                Ok(()) => {}
                Err(PolicyError::Final(code)) => {
                    tracing::error!(%in_id, code,
                        "inbound: the server refused the report of a mailbox's message; kept");
                    return Reported::Refused;
                }
                Err(e) => {
                    tracing::warn!(%in_id, error = %e, "inbound: report failed; retrying");
                    return Reported::Unanswered;
                }
            }
            if let Err(e) = spool.mark_reported(in_id).await {
                tracing::error!(%in_id, error = %e, "inbound: marking reported failed");
                return Reported::Unanswered;
            }
            env.reported = true;
        }
        self.queue(&env);
        Reported::Done
    }

    /// Start every copy the schedule allows now. Returns how many, and when the next could start.
    fn fill(&self) -> (usize, Option<Instant>) {
        let mut tasks = lock(&self.inner.tasks);
        while let Some(r) = tasks.try_join_next() {
            if r.is_err_and(|e| e.is_panic()) {
                tracing::error!("inbound: a mailbox delivery task panicked");
            }
        }
        let (now, now_u) = (Instant::now(), now_unix());
        let (claims, next): (Vec<Claim>, _) = {
            let mut s = lock(&self.inner.slots);
            let claims = std::iter::from_fn(|| s.pick(now, now_u)).collect();
            (claims, s.next_start(now, now_u))
        };
        let n = claims.len();
        for claim in claims {
            let slot = Slot {
                inner: self.inner.clone(),
                claim,
                outcome: None,
            };
            tasks.spawn(self.clone().one(slot));
        }
        (n, next)
    }

    /// Try one copy and settle it in the spool; the slot goes back when `slot` drops.
    async fn one(self, mut slot: Slot) {
        let out = self.attempt(&slot.claim).await;
        slot.outcome = Some(out);
    }
}

/// `None`: never.
async fn sleep_until(t: Option<Instant>) {
    match t {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
