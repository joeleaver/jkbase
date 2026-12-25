//! After `250`: report each spooled message to the server, then deliver its copies.
//!
//! A message is reported (`/v1/inbound/accepted`, idempotent) before any copy goes out, so the
//! server meters and counts it once whatever happens later. A `409` there means the server won't
//! take it (a recipient's domain changed hands between RCPT and now): the whole message is
//! dropped. Then each due copy is handed over (`/v1/inbound/deliver`) in the order
//! [`super::schedule`] sets, which is what keeps one tenant's apps from delaying another's mail:
//! delivered or never deliverable → the copy is done; retry → backoff, until the copy has been
//! waiting [`INBOUND_RETRY_WINDOW_SECS`], when it's reported failed and dropped. Nothing bounces.
//!
//! The spool is read whole only on a rescan: when mail arrives (at most once per
//! [`MIN_RESCAN`]) and every [`IDLE`]. Between rescans the schedule keeps the copies' state in
//! memory and each settled copy only refills the free slots from it, so a big spool isn't read
//! again per delivery. A body is read only by the try that sends it: at most [`CONCURRENCY`] in
//! memory.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jkbase_common::mail_inbound::{
    AcceptedRecipient, AcceptedReport, DeliverMeta, DeliverResponse, INBOUND_RETRY_WINDOW_SECS,
    InboundFailedReport,
};
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::policy::InboundPolicy;
pub use super::schedule::{CONCURRENCY, PER_TENANT};
use super::schedule::{
    Claim, CopyKey, FAST_FAIL, FAULT_REST, Outcome, SERVER_REST, Schedule, Server, rest_for,
    unit_of,
};
use super::spool::{Copy, InboundEnvelope, InboundSpool};
use crate::now_unix;
use crate::policy::PolicyError;

/// Rescan this often with nothing else to do: unreported mail, and anything changed behind the
/// dispatcher's back.
pub const IDLE: Duration = Duration::from_secs(30);
/// Arriving mail rescans the spool no more often than this, however fast it comes.
pub const MIN_RESCAN: Duration = Duration::from_secs(1);
/// A report that failed is tried again after this, not on every rescan.
pub const REPORT_RETRY: Duration = Duration::from_secs(30);

/// Seconds to wait after the `attempts`-th failed try: 1 min doubling, capped at 1 h.
pub fn backoff(attempts: u32) -> u64 {
    60u64.saturating_mul(1 << attempts.min(6)).min(3600)
}

/// Clones share one dispatcher.
#[derive(Clone)]
pub struct Dispatcher {
    inner: Arc<Inner>,
}

struct Inner {
    spool: Arc<InboundSpool>,
    policy: Arc<dyn InboundPolicy>,
    /// From the MX, on each accept: rescan.
    wake: Arc<Notify>,
    /// On each settle: refill the slots (no rescan).
    kick: Notify,
    /// Signalled whenever a copy settles, for [`Dispatcher::idle`].
    settled: Notify,
    sched: Mutex<Schedule>,
    tasks: Mutex<JoinSet<()>>,
    /// Unreported message → its report isn't tried again before then.
    reports: Mutex<HashMap<String, Instant>>,
}

/// What one copy's try came to.
enum Done {
    /// Delivered, or never deliverable: remove the copy.
    Finish,
    /// Try again at this time.
    Later(u64),
    /// The server can't be reached: the copy stays as it is.
    Unchanged,
}

/// A copy's hold on its slot. Dropping it hands the slot back whatever happened to the try:
/// settled, cut on stop, or panicked, so no flight entry or tenant count can leak.
struct Slot {
    inner: Arc<Inner>,
    claim: Claim,
    outcome: Option<Outcome>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let out = self.outcome.take().unwrap_or_else(|| {
            if std::thread::panicking() {
                tracing::error!(in_id = %self.claim.key.in_id, project = %self.claim.key.project,
                    "inbound: a delivery panicked; the tenant rests");
                Outcome::requeue(self.claim.at, FAULT_REST, Server::Silent)
            } else {
                // Cut on stop: the copy stays spooled as it was.
                Outcome::requeue(self.claim.at, Duration::ZERO, Server::Silent)
            }
        });
        lock(&self.inner.sched).finish(&self.claim, out, Instant::now());
        self.inner.settled.notify_waiters();
        self.inner.kick.notify_one();
    }
}

/// A poisoned lock still holds consistent state: every change under these is a few infallible
/// map operations.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `t` as a unix time, rounded up.
fn to_unix(t: Instant, now: Instant) -> u64 {
    let d = t.saturating_duration_since(now);
    now_unix() + d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

impl Dispatcher {
    pub fn new(
        spool: Arc<InboundSpool>,
        policy: Arc<dyn InboundPolicy>,
        wake: Arc<Notify>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                spool,
                policy,
                wake,
                kick: Notify::new(),
                settled: Notify::new(),
                sched: Mutex::new(Schedule::default()),
                tasks: Mutex::new(JoinSet::new()),
                reports: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Until `stop`; copies in flight are then cut (each stays spooled and is tried again).
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        let mut rescan_at = Instant::now();
        let mut last_scan = rescan_at;
        loop {
            if *stop.borrow() {
                break;
            }
            if Instant::now() >= rescan_at {
                self.scan().await;
                last_scan = Instant::now();
                rescan_at = last_scan + IDLE;
            }
            let (_, start) = self.fill();
            if let Some(t) = self.report_due() {
                rescan_at = rescan_at.min(t.max(last_scan + MIN_RESCAN));
            }
            let deadline = start.map_or(rescan_at, |t| t.min(rescan_at));
            tokio::select! {
                _ = self.inner.wake.notified() => {
                    rescan_at = rescan_at.min(last_scan + MIN_RESCAN);
                }
                _ = self.inner.kick.notified() => {}
                _ = tokio::time::sleep_until(deadline) => {}
                r = stop.changed() => if r.is_err() { break },
            }
        }
        let mut tasks = std::mem::take(&mut *lock(&self.inner.tasks));
        tasks.shutdown().await;
    }

    /// One pass: rescan the spool (reporting what the server doesn't have yet), then start every
    /// due copy the schedule allows. It doesn't wait for them. Returns the earliest time a copy
    /// not started could start.
    pub async fn pass(&self) -> Option<u64> {
        self.scan().await;
        let _ = self.fill();
        self.next_due()
    }

    /// Pass, wait for what it started, again, until a pass starts nothing; then the earliest
    /// time a copy could start. For tests and tools: `run` never waits on a slow app. Ends under
    /// an outage too: the server gate and the report retry hold the next pass back.
    pub async fn settle(&self) -> Option<u64> {
        loop {
            self.scan().await;
            let (started, _) = self.fill();
            self.idle().await;
            if started == 0 {
                return self.next_due();
            }
        }
    }

    /// Until no copy is in flight.
    pub async fn idle(&self) {
        loop {
            let settled = self.inner.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if lock(&self.inner.sched).flight.is_empty() {
                return;
            }
            settled.await;
        }
    }

    fn next_due(&self) -> Option<u64> {
        let now = Instant::now();
        let start = lock(&self.inner.sched).next_start(now, now_unix());
        let due = match (start, self.report_due()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let queued = lock(&self.inner.sched).queued() > 0;
        // Due now but every slot it could use is busy: a settle will start it.
        due.map(|t| to_unix(t, now))
            .or_else(|| queued.then(now_unix))
    }

    fn report_due(&self) -> Option<Instant> {
        lock(&self.inner.reports).values().min().copied()
    }

    /// Log the tasks that ended by panicking (their slots are back already: [`Slot`]).
    fn reap(&self) {
        let mut tasks = lock(&self.inner.tasks);
        while let Some(r) = tasks.try_join_next() {
            if let Err(e) = r
                && e.is_panic()
            {
                tracing::error!(error = %e, "inbound: a delivery task panicked");
            }
        }
    }

    /// Read the spool whole, report what the server doesn't have yet, and hand every copy of a
    /// reported message to the schedule.
    async fn scan(&self) {
        self.reap();
        let all = match self.inner.spool.all().await {
            Ok(a) => a,
            Err(e) => {
                tracing::error!(error = %e, "inbound dispatch: reading the spool failed");
                return;
            }
        };
        let mut copies = Vec::new();
        let mut seen = HashSet::new();
        for env in all {
            seen.insert(env.in_id.clone());
            let env = if env.reported {
                env
            } else {
                let held = lock(&self.inner.reports).get(&env.in_id).copied();
                if held.is_some_and(|t| t > Instant::now()) {
                    continue;
                }
                match self.report(env).await {
                    None => continue,
                    Some(e) if e.reported => {
                        lock(&self.inner.reports).remove(&e.in_id);
                        e
                    }
                    Some(e) => {
                        let t = Instant::now() + REPORT_RETRY;
                        lock(&self.inner.reports).insert(e.in_id, t);
                        continue;
                    }
                }
            };
            for c in env.copies {
                let unit = unit_of(&c.project_id, &c.tenant);
                let key = CopyKey {
                    in_id: env.in_id.clone(),
                    project: c.project_id,
                    recipient: c.recipient,
                };
                copies.push((key, unit, c.next_attempt_unix));
            }
        }
        lock(&self.inner.reports).retain(|id, _| seen.contains(id));
        lock(&self.inner.sched).rebuild(copies, Instant::now());
    }

    /// Start every copy the schedule allows now. Returns how many, and when the next could
    /// start: read under the same lock and clock as the picks, so a rest or due time ending
    /// between the two can't be missed until the next rescan.
    fn fill(&self) -> (usize, Option<Instant>) {
        self.reap();
        let (now, now_u) = (Instant::now(), now_unix());
        let (claims, next): (Vec<Claim>, _) = {
            let mut s = lock(&self.inner.sched);
            let claims = std::iter::from_fn(|| s.pick(now, now_u)).collect();
            (claims, s.next_start(now, now_u))
        };
        let n = claims.len();
        let mut tasks = lock(&self.inner.tasks);
        for claim in claims {
            let slot = Slot {
                inner: self.inner.clone(),
                claim,
                outcome: None,
            };
            let me = self.clone();
            tasks.spawn(async move { me.one(slot).await });
        }
        (n, next)
    }

    /// Try one copy and settle it in the spool; the slot goes back when `slot` drops.
    async fn one(self, mut slot: Slot) {
        let began = Instant::now();
        let out = self.attempt(&slot.claim, began).await;
        slot.outcome = Some(out);
    }

    async fn attempt(&self, claim: &Claim, began: Instant) -> Outcome {
        let spool = &self.inner.spool;
        let k = &claim.key;
        // The schedule's copy of the state may be older than a settle: re-read it first.
        let env = match spool.get(&k.in_id).await {
            Ok(Some(env)) if env.reported => env,
            Ok(_) => return Outcome::settled(Server::Silent),
            Err(e) => {
                tracing::error!(in_id = %k.in_id, error = %e, "inbound: envelope unreadable");
                return Outcome::requeue(claim.at, FAULT_REST, Server::Silent);
            }
        };
        let Some(c) = env
            .copies
            .iter()
            .find(|c| c.project_id == k.project && c.recipient == k.recipient)
        else {
            return Outcome::settled(Server::Silent);
        };
        if c.next_attempt_unix > now_unix() {
            return Outcome::requeue(c.next_attempt_unix, Duration::ZERO, Server::Silent);
        }
        let (id, p, r) = (&k.in_id, &k.project, &k.recipient);
        let old = c.next_attempt_unix;
        // `floor`: a fault on our side rests the tenant however quick it was.
        let (done, server, floor) = match spool.read_body(id).await {
            Ok(body) => {
                let (done, server) = self.try_copy(&env, c, &body).await;
                (done, server, Duration::ZERO)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::error!(in_id = %id, "inbound: body missing; message dropped");
                return match spool.drop_message(id).await {
                    Ok(()) => Outcome::dropped(),
                    Err(e) => {
                        tracing::error!(in_id = %id, error = %e, "inbound: drop failed");
                        Outcome::requeue(old, FAULT_REST, Server::Silent)
                    }
                };
            }
            Err(e) => {
                tracing::error!(in_id = %id, error = %e, "inbound: body unreadable");
                let reason = format!("body unreadable: {e}");
                let (done, server) = self.after_retry(&env, c, reason).await;
                (done, server, FAULT_REST)
            }
        };
        let held = began.elapsed();
        let rest = rest_for(held).max(floor);
        match done {
            Done::Finish => match spool.finish_copy(id, p, r).await {
                Ok(()) => Outcome::settled(server),
                Err(e) => {
                    tracing::error!(in_id = %id, error = %e, "inbound: settling a copy failed");
                    Outcome::requeue(old, rest.max(FAULT_REST), server)
                }
            },
            Done::Later(at) => match spool.reschedule_copy(id, p, r, at).await {
                Ok(()) => Outcome::requeue(at, rest, server),
                Err(e) => {
                    tracing::error!(in_id = %id, error = %e, "inbound: settling a copy failed");
                    Outcome::requeue(old, rest.max(FAULT_REST), server)
                }
            },
            // Fast: the server's trouble, so the gate closes and this tenant steps back.
            // Slow: a hang the app may have caused, so only the tenant rests (as long as it
            // held the slot).
            Done::Unchanged if server == Server::Down && held < FAST_FAIL => {
                Outcome::requeue(old, rest.max(SERVER_REST), Server::Down)
            }
            Done::Unchanged => {
                let server = if server == Server::Down {
                    Server::Silent
                } else {
                    server
                };
                Outcome::requeue(old, rest, server)
            }
        }
    }

    /// Make sure the server has the message. `None`: it's gone (refused and dropped).
    async fn report(&self, mut env: InboundEnvelope) -> Option<InboundEnvelope> {
        let report = AcceptedReport {
            in_id: env.in_id.clone(),
            envelope_from: env.envelope_from.clone(),
            remote_ip: env.remote_ip.clone(),
            size: env.size,
            recipients: env
                .copies
                .iter()
                .map(|c| AcceptedRecipient {
                    project_id: c.project_id.clone(),
                    recipient: c.recipient.clone(),
                    mailbox: None,
                })
                .collect(),
            received_unix: env.received_unix,
        };
        match self.inner.policy.accepted(&report).await {
            Ok(()) => {
                match self.inner.spool.mark_reported(&env.in_id).await {
                    Ok(()) => env.reported = true,
                    Err(e) => {
                        tracing::error!(in_id = %env.in_id, error = %e, "inbound: marking reported failed")
                    }
                }
                Some(env)
            }
            // The one refusal that means "not this message": a recipient's domain changed hands.
            Err(PolicyError::Final(409)) => {
                tracing::warn!(in_id = %env.in_id, "inbound: server refused the message; dropped");
                if let Err(e) = self.inner.spool.drop_message(&env.in_id).await {
                    tracing::error!(in_id = %env.in_id, error = %e, "inbound: drop failed");
                }
                None
            }
            Err(e) => {
                tracing::warn!(in_id = %env.in_id, error = %e, "inbound: report failed; retrying");
                Some(env)
            }
        }
    }

    async fn try_copy(&self, env: &InboundEnvelope, c: &Copy, body: &[u8]) -> (Done, Server) {
        let meta = DeliverMeta {
            in_id: env.in_id.clone(),
            project_id: c.project_id.clone(),
            recipient: c.recipient.clone(),
            envelope_from: env.envelope_from.clone(),
            auth_results: env.auth_results.clone(),
            remote_ip: env.remote_ip.clone(),
            body_sha256: env.sha256.clone(),
            mailbox: None,
            body_lost: false,
        };
        let reason = match self.inner.policy.deliver(&meta, body).await {
            Ok(DeliverResponse::Delivered) => {
                tracing::info!(in_id = %env.in_id, project = %c.project_id, "inbound: delivered");
                return (Done::Finish, Server::Answered);
            }
            Ok(DeliverResponse::Failed { reason }) => {
                tracing::warn!(in_id = %env.in_id, project = %c.project_id, %reason,
                    "inbound: undeliverable; dropped");
                return (Done::Finish, Server::Answered);
            }
            Err(PolicyError::Final(code)) => {
                tracing::warn!(in_id = %env.in_id, project = %c.project_id, code,
                    "inbound: server refused the copy; dropped");
                return (Done::Finish, Server::Answered);
            }
            Ok(DeliverResponse::Retry { reason, .. }) => reason,
            // Said of mailboxes' copies, and there are none here. Nothing to drop an app's on.
            Ok(
                other @ (DeliverResponse::Deleted
                | DeliverResponse::Purged
                | DeliverResponse::SetAside
                | DeliverResponse::Lost
                | DeliverResponse::Hold { .. }),
            ) => {
                tracing::error!(in_id = %env.in_id, answer = ?other, "inbound: not an app copy's answer");
                return (Done::Unchanged, Server::Answered);
            }
            Err(PolicyError::Retryable(e)) => {
                // Not the app's fault: no attempt counted, and the window only closes on an
                // answer from the server (the failed report needs it anyway).
                tracing::warn!(in_id = %env.in_id, error = %e, "inbound: server unavailable");
                return (Done::Unchanged, Server::Down);
            }
        };
        let (done, server) = match self.after_retry(env, c, reason).await {
            // The deliver itself was answered.
            (done, Server::Silent) => (done, Server::Answered),
            other => other,
        };
        (done, server)
    }

    /// A try that may succeed later: back off, or past the window report it failed and drop it.
    /// The [`Server`] is what the failed report met (`Silent`: none was sent).
    async fn after_retry(&self, env: &InboundEnvelope, c: &Copy, reason: String) -> (Done, Server) {
        let now = now_unix();
        if now >= env.received_unix + INBOUND_RETRY_WINDOW_SECS {
            let report = InboundFailedReport {
                in_id: env.in_id.clone(),
                project_id: c.project_id.clone(),
                recipient: c.recipient.clone(),
                reason: "retry window expired".into(),
            };
            return match self.inner.policy.failed(&report).await {
                Ok(()) | Err(PolicyError::Final(_)) => {
                    tracing::warn!(in_id = %env.in_id, project = %c.project_id, %reason,
                        "inbound: retry window expired; dropped");
                    (Done::Finish, Server::Answered)
                }
                Err(_) => (Done::Unchanged, Server::Down),
            };
        }
        tracing::info!(in_id = %env.in_id, project = %c.project_id, %reason, attempts = c.attempts,
            "inbound: delivery deferred");
        (Done::Later(now + backoff(c.attempts)), Server::Silent)
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
