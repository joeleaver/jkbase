//! After `250`: report each spooled message to the server, then deliver its copies.
//!
//! A message is reported (`/v1/inbound/accepted`, idempotent) before any copy goes out, so the
//! server meters and counts it once whatever happens later. A `409` there means the server won't
//! take it (a recipient's domain changed hands between RCPT and now): the whole message is
//! dropped. Then each copy that is due is handed over (`/v1/inbound/deliver`), [`CONCURRENCY`] at
//! a time across all messages and [`PER_PROJECT`] for one project, so a slow app delays only
//! its own mail:
//! delivered or never deliverable → the copy is done; retry → backoff, until the copy has been
//! waiting [`INBOUND_RETRY_WINDOW_SECS`], when it's reported failed and dropped. Nothing bounces.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jkbase_common::mail_inbound::{
    AcceptedRecipient, AcceptedReport, DeliverMeta, DeliverResponse, INBOUND_RETRY_WINDOW_SECS,
    InboundFailedReport,
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;

use super::policy::InboundPolicy;
use super::spool::{Copy, InboundEnvelope, InboundSpool};
use crate::now_unix;
use crate::policy::PolicyError;

/// Copies handed over at once, across every message. Each holds its message in memory and a
/// server slot.
const CONCURRENCY: usize = 8;
/// Of those, at most this many for one project: an app that hangs (or a sender filling one
/// project's queue) slows that project only, never the others' mail.
const PER_PROJECT: usize = 2;
/// With nothing due, look again this often (a wake comes sooner on each accept and each
/// settled copy).
const IDLE: Duration = Duration::from_secs(30);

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
    wake: Arc<Notify>,
    slots: Arc<Semaphore>,
    flight: Mutex<Flight>,
    tasks: Mutex<JoinSet<()>>,
    /// Signalled whenever a copy settles.
    settled: Notify,
}

#[derive(Default)]
struct Flight {
    copies: HashSet<(String, String, String)>,
    per_project: HashMap<String, usize>,
}

/// What one copy's try came to.
enum Done {
    /// Delivered, or never deliverable: remove the copy.
    Finish,
    /// Try again at this time.
    Later(u64),
    /// The server can't be reached: leave the copy as it is for the next pass.
    Unchanged,
    /// The body is gone (it can't be delivered, ever): drop the message.
    Lost,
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
                slots: Arc::new(Semaphore::new(CONCURRENCY)),
                flight: Mutex::new(Flight::default()),
                tasks: Mutex::new(JoinSet::new()),
                settled: Notify::new(),
            }),
        }
    }

    /// Until `stop`; copies in flight are then cut (each stays spooled and is tried again).
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        loop {
            if *stop.borrow() {
                break;
            }
            let next = self.pass().await;
            let wait = next.map_or(IDLE, |t| {
                Duration::from_secs(t.saturating_sub(now_unix()).max(1)).min(IDLE)
            });
            tokio::select! {
                _ = self.inner.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
                _ = stop.changed() => {}
            }
        }
        self.inner.tasks.lock().unwrap().abort_all();
    }

    /// One pass over the spool: report what the server doesn't have yet, and start every due
    /// copy that a slot (overall and for its project) allows. It doesn't wait for them: each
    /// wakes the loop when it settles. Returns the earliest time a copy not started is due.
    pub async fn pass(&self) -> Option<u64> {
        self.pass_counted().await.0
    }

    /// Pass, wait for what it started, again, until a pass starts nothing; then the earliest
    /// time a copy is due. For tests and tools: `run` never waits on a slow app.
    pub async fn settle(&self) -> Option<u64> {
        loop {
            let (next, started) = self.pass_counted().await;
            self.idle().await;
            if started == 0 {
                return next;
            }
        }
    }

    /// Until no copy is in flight.
    pub async fn idle(&self) {
        loop {
            let settled = self.inner.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if self.inner.flight.lock().unwrap().copies.is_empty() {
                return;
            }
            settled.await;
        }
    }

    async fn pass_counted(&self) -> (Option<u64>, usize) {
        let inner = &self.inner;
        {
            let mut tasks = inner.tasks.lock().unwrap();
            while tasks.try_join_next().is_some() {}
        }
        let all = match inner.spool.all().await {
            Ok(a) => a,
            Err(e) => {
                tracing::error!(error = %e, "inbound dispatch: reading the spool failed");
                return (None, 0);
            }
        };
        let mut next: Option<u64> = None;
        let mut soon = |t: u64| next = Some(next.map_or(t, |n: u64| n.min(t)));
        let mut started = 0;
        for env in all {
            let Some(env) = self.report(env).await else {
                continue;
            };
            if !env.reported {
                soon(now_unix() + 60);
                continue;
            }
            let env = Arc::new(env);
            let now = now_unix();
            for c in &env.copies {
                if c.next_attempt_unix > now {
                    soon(c.next_attempt_unix);
                    continue;
                }
                // Busy (overall or for its project): the copy that settles wakes the next pass.
                let key = (env.in_id.clone(), c.project_id.clone(), c.recipient.clone());
                let Some(permit) = self.claim(&key) else {
                    continue;
                };
                started += 1;
                let me = self.clone();
                let (env, c) = (env.clone(), c.clone());
                inner
                    .tasks
                    .lock()
                    .unwrap()
                    .spawn(async move { me.one(env, c, key, permit).await });
            }
        }
        (next, started)
    }

    /// A slot for this copy, or `None` while it's in flight or the slots are taken.
    fn claim(&self, key: &(String, String, String)) -> Option<OwnedSemaphorePermit> {
        let mut f = self.inner.flight.lock().unwrap();
        if f.copies.contains(key) || f.per_project.get(&key.1).copied().unwrap_or(0) >= PER_PROJECT
        {
            return None;
        }
        let permit = self.inner.slots.clone().try_acquire_owned().ok()?;
        f.copies.insert(key.clone());
        *f.per_project.entry(key.1.clone()).or_default() += 1;
        Some(permit)
    }

    /// Try one copy, settle it in the spool, give its slot back.
    async fn one(
        self,
        env: Arc<InboundEnvelope>,
        c: Copy,
        key: (String, String, String),
        permit: OwnedSemaphorePermit,
    ) {
        let inner = &self.inner;
        let done = match inner.spool.read_body(&env.in_id).await {
            Ok(body) => self.try_copy(&env, &c, &body).await,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Done::Lost,
            Err(e) => {
                tracing::error!(in_id = %env.in_id, error = %e, "inbound: body unreadable");
                self.after_retry(&env, &c, format!("body unreadable: {e}"))
                    .await
            }
        };
        let (id, p, r) = (&env.in_id, &c.project_id, &c.recipient);
        let settled = match done {
            Done::Finish => inner.spool.finish_copy(id, p, r).await,
            Done::Later(at) => inner.spool.reschedule_copy(id, p, r, at).await,
            Done::Unchanged => Ok(()),
            Done::Lost => {
                tracing::error!(in_id = %id, "inbound: body missing; message dropped");
                inner.spool.drop_message(id).await
            }
        };
        if let Err(e) = settled {
            tracing::error!(in_id = %id, error = %e, "inbound: settling a copy failed");
        }
        drop(permit);
        {
            let mut f = inner.flight.lock().unwrap();
            f.copies.remove(&key);
            if let Some(n) = f.per_project.get_mut(&key.1) {
                *n -= 1;
                if *n == 0 {
                    f.per_project.remove(&key.1);
                }
            }
        }
        inner.settled.notify_waiters();
        inner.wake.notify_one();
    }

    /// Make sure the server has the message. `None`: it's gone (refused and dropped).
    async fn report(&self, mut env: InboundEnvelope) -> Option<InboundEnvelope> {
        if env.reported {
            return Some(env);
        }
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

    async fn try_copy(&self, env: &InboundEnvelope, c: &Copy, body: &[u8]) -> Done {
        let meta = DeliverMeta {
            in_id: env.in_id.clone(),
            project_id: c.project_id.clone(),
            recipient: c.recipient.clone(),
            envelope_from: env.envelope_from.clone(),
            auth_results: env.auth_results.clone(),
            remote_ip: env.remote_ip.clone(),
            body_sha256: env.sha256.clone(),
        };
        let reason = match self.inner.policy.deliver(&meta, body).await {
            Ok(DeliverResponse::Delivered) => {
                tracing::info!(in_id = %env.in_id, project = %c.project_id, "inbound: delivered");
                return Done::Finish;
            }
            Ok(DeliverResponse::Failed { reason }) => {
                tracing::warn!(in_id = %env.in_id, project = %c.project_id, %reason,
                    "inbound: undeliverable; dropped");
                return Done::Finish;
            }
            Err(PolicyError::Final(code)) => {
                tracing::warn!(in_id = %env.in_id, project = %c.project_id, code,
                    "inbound: server refused the copy; dropped");
                return Done::Finish;
            }
            Ok(DeliverResponse::Retry { reason }) => reason,
            Err(PolicyError::Retryable(e)) => {
                // Not the app's fault: no attempt counted, and the window only closes on an
                // answer from the server (the failed report needs it anyway).
                tracing::warn!(in_id = %env.in_id, error = %e, "inbound: server unavailable");
                return Done::Unchanged;
            }
        };
        self.after_retry(env, c, reason).await
    }

    /// A try that may succeed later: back off, or past the window report it failed and drop it.
    async fn after_retry(&self, env: &InboundEnvelope, c: &Copy, reason: String) -> Done {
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
                    Done::Finish
                }
                Err(_) => Done::Unchanged,
            };
        }
        tracing::info!(in_id = %env.in_id, project = %c.project_id, %reason, attempts = c.attempts,
            "inbound: delivery deferred");
        Done::Later(now + backoff(c.attempts))
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
