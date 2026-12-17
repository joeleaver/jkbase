//! The delivery worker (§4(d) "Queue"): due envelopes → server check → backend → report.
//!
//! Delivery is at-least-once. SES has no idempotency key, so a crash between the provider's accept
//! and the envelope recording it resends once; the stable `Message-ID` lets receivers dedupe. What
//! the worker guarantees instead:
//! - once a provider id is recorded in the envelope, the message is **never resubmitted**; only
//!   the `submitted` report is retried until the server has it;
//! - a pause (admin, gate, global) holds mail already spooled, because every attempt asks `check`
//!   first;
//! - nothing waits forever: a message not handed off within [`HORIZON_SECS`] of its creation is
//!   reported `failed "expired"`;
//! - a server that is down or answers 5xx never costs mail: the envelope stays and the report is
//!   retried. A 4xx (409: "this can never apply") is final, and the envelope goes.

use std::sync::Arc;
use std::time::Duration;

use jkbase_common::mail_address::canonical_address;
use jkbase_common::mail_edge::CheckResponse;
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;

use crate::backend::{DeliveryBackend, Submission, SubmitError};
use crate::policy::{PolicyClient, PolicyError};
use crate::spool::{Envelope, Spool};

/// First retry delay after a temporary provider failure; doubles per attempt.
pub const BACKOFF_BASE_SECS: u64 = 30;
pub const BACKOFF_MAX_SECS: u64 = 3600;
/// From creation; past this an unsent message fails (§4(d): "up to 24 h").
pub const HORIZON_SECS: u64 = 24 * 3600;
/// A held (paused) message asks again after this.
pub const HOLD_SECS: u64 = 300;
/// The server was unreachable or answered 5xx: ask again after this.
pub const SERVER_RETRY_SECS: u64 = 30;
/// Submissions in flight at once.
pub const DEFAULT_CONCURRENCY: usize = 8;
/// With nothing to wake it, the loop looks for due work this often.
const POLL: Duration = Duration::from_secs(1);

/// Delay before attempt `attempts + 1`, given `attempts` temporary failures so far (≥ 1):
/// 30 s, 60 s, 120 s … capped at an hour.
pub fn backoff(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(16);
    (BACKOFF_BASE_SECS << shift).min(BACKOFF_MAX_SECS)
}

/// When to try a not-yet-sent message next: `now + delay`, but never past its horizon, so expiry
/// is reported on time rather than up to an hour late.
pub fn schedule(env: &Envelope, now: u64, delay: u64) -> u64 {
    now.saturating_add(delay)
        .min(env.created_unix.saturating_add(HORIZON_SECS))
}

/// What one tick did, for tests and logs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TickStats {
    /// Envelopes settled and removed from the spool.
    pub settled: usize,
    /// Envelopes kept for a later attempt.
    pub deferred: usize,
    pub releases: usize,
}

struct Inner {
    spool: Arc<Spool>,
    policy: Arc<dyn PolicyClient>,
    backend: Arc<dyn DeliveryBackend>,
    concurrency: usize,
}

#[derive(Clone)]
pub struct Worker {
    inner: Arc<Inner>,
    /// Kicked by the API after each accept, so new mail doesn't wait for the poll.
    wake: Arc<Notify>,
}

enum Outcome {
    Settled,
    Deferred,
}

impl Worker {
    pub fn new(
        spool: Arc<Spool>,
        policy: Arc<dyn PolicyClient>,
        backend: Arc<dyn DeliveryBackend>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                spool,
                policy,
                backend,
                concurrency: DEFAULT_CONCURRENCY,
            }),
            wake: Arc::new(Notify::new()),
        }
    }

    pub fn wake_handle(&self) -> Arc<Notify> {
        self.wake.clone()
    }

    /// Run forever on the wall clock.
    pub async fn run(self) {
        loop {
            if let Err(e) = self.tick(crate::now_unix()).await {
                tracing::error!(error = %e, "mail worker: spool read failed");
            }
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(POLL) => {}
            }
        }
    }

    /// Process everything due at `now` (pending releases first), then return. Each envelope is
    /// handled by exactly one task per tick.
    pub async fn tick(&self, now: u64) -> Result<TickStats, crate::spool::SpoolError> {
        let mut stats = TickStats {
            releases: self.releases().await?,
            ..TickStats::default()
        };
        let due = self.inner.spool.due(now).await?;
        let sem = Arc::new(Semaphore::new(self.inner.concurrency.max(1)));
        let mut set = JoinSet::new();
        for env in due {
            let inner = self.inner.clone();
            let permit = sem.clone().acquire_owned().await.expect("semaphore open");
            set.spawn(async move {
                let _permit = permit;
                inner.process(env, now).await
            });
        }
        while let Some(r) = set.join_next().await {
            match r {
                Ok(Outcome::Settled) => stats.settled += 1,
                Ok(Outcome::Deferred) => stats.deferred += 1,
                Err(e) => {
                    tracing::error!(error = %e, "mail worker task panicked");
                    stats.deferred += 1;
                }
            }
        }
        Ok(stats)
    }

    /// Give back reservations for sends that never made it into the spool.
    async fn releases(&self) -> Result<usize, crate::spool::SpoolError> {
        let mut n = 0;
        for id in self.inner.spool.pending_releases().await? {
            match self.inner.policy.release(&id).await {
                // A 409 means it's already settled one way or another: nothing to give back.
                Ok(()) | Err(PolicyError::Final(_)) => {
                    self.inner.spool.clear_release(&id).await?;
                    n += 1;
                }
                Err(e) => tracing::warn!(send_id = %id, error = %e, "mail release deferred"),
            }
        }
        Ok(n)
    }
}

impl Inner {
    async fn process(&self, mut env: Envelope, now: u64) -> Outcome {
        if let Some(id) = env.submitted.clone() {
            return self.report_submitted(env, &id, now).await;
        }
        if let Some(reason) = env.failed.clone() {
            return self.report_failed(env, &reason, now).await;
        }
        if now >= env.created_unix.saturating_add(HORIZON_SECS) {
            return self.report_failed(env, "expired", now).await;
        }
        let recipients = match self.policy.check(&env.send_id).await {
            Ok(CheckResponse::Proceed { recipients }) => {
                match allowed(&env.recipients, &recipients) {
                    Some(r) => r,
                    None => {
                        tracing::error!(send_id = %env.send_id,
                            "mail check named recipients this send doesn't have; not sending");
                        let next = schedule(&env, now, SERVER_RETRY_SECS);
                        return self.defer(env, next).await;
                    }
                }
            }
            Ok(CheckResponse::Hold { reason }) => {
                tracing::info!(send_id = %env.send_id, %reason, "mail held");
                let next = schedule(&env, now, HOLD_SECS);
                return self.defer(env, next).await;
            }
            Ok(CheckResponse::Drop { reason }) => {
                tracing::info!(send_id = %env.send_id, %reason, "mail dropped by the server");
                return self.report_failed(env, "dropped", now).await;
            }
            Err(e) => {
                // A 4xx here is a protocol fault, not a verdict: keep the mail; the horizon
                // still ends it.
                tracing::warn!(send_id = %env.send_id, error = %e, "mail check failed");
                let next = schedule(&env, now, SERVER_RETRY_SECS);
                return self.defer(env, next).await;
            }
        };
        let body = match self.spool.read_body(&env.send_id).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::error!(send_id = %env.send_id, "mail body missing from the spool");
                return self.report_failed(env, "spool_body_lost", now).await;
            }
            Err(e) => {
                tracing::error!(send_id = %env.send_id, error = %e, "mail body unreadable");
                let next = schedule(&env, now, SERVER_RETRY_SECS);
                return self.defer(env, next).await;
            }
        };
        let sub = Submission {
            msg_id: &env.msg_id,
            raw: &body,
            from: &env.from,
            recipients: &recipients,
            provider_tenant: &env.provider_tenant,
            configuration_set: &env.configuration_set,
        };
        match self.backend.submit(&sub).await {
            Ok(id) => {
                // Record the id before reporting: from here on this message is never resubmitted.
                env.submitted = Some(id.clone());
                if let Err(e) = self.spool.update(&env).await {
                    tracing::error!(send_id = %env.send_id, error = %e,
                        "mail: couldn't record the provider id; a crash now would resend");
                }
                tracing::info!(send_id = %env.send_id, provider_id = %id, "mail submitted");
                self.report_submitted(env, &id, now).await
            }
            Err(SubmitError::Temporary(code)) => {
                env.attempts = env.attempts.saturating_add(1);
                let next = schedule(&env, now, backoff(env.attempts));
                tracing::warn!(send_id = %env.send_id, %code, attempts = env.attempts,
                    "mail submit failed temporarily");
                self.defer(env, next).await
            }
            Err(SubmitError::Permanent(code)) => {
                tracing::warn!(send_id = %env.send_id, %code, "mail refused by the provider");
                self.report_failed(env, &code, now).await
            }
        }
    }

    async fn report_submitted(&self, env: Envelope, id: &str, now: u64) -> Outcome {
        match self.policy.submitted(&env.send_id, id).await {
            Ok(()) => self.settle(env).await,
            Err(PolicyError::Final(status)) => {
                // The server will never record it (settled meanwhile, or a duplicate provider
                // id). Retrying can't change that, and resubmitting would double-send.
                tracing::error!(send_id = %env.send_id, status, "mail submitted report refused");
                self.settle(env).await
            }
            Err(e) => {
                tracing::warn!(send_id = %env.send_id, error = %e, "mail submitted report deferred");
                self.defer(env, now + SERVER_RETRY_SECS).await
            }
        }
    }

    async fn report_failed(&self, mut env: Envelope, reason: &str, now: u64) -> Outcome {
        match self.policy.failed(&env.send_id, reason).await {
            // 409: already settled (e.g. the server dropped it). Either way it's over.
            Ok(()) | Err(PolicyError::Final(_)) => self.settle(env).await,
            Err(e) => {
                tracing::warn!(send_id = %env.send_id, error = %e, "mail failed report deferred");
                env.failed = Some(reason.to_owned());
                self.defer(env, now + SERVER_RETRY_SECS).await
            }
        }
    }

    async fn settle(&self, env: Envelope) -> Outcome {
        match self.spool.remove(&env).await {
            Ok(()) => Outcome::Settled,
            Err(e) => {
                // Left in the spool, it's re-reported next time (a 200 or 409, both settle it).
                tracing::error!(send_id = %env.send_id, error = %e, "mail spool remove failed");
                Outcome::Deferred
            }
        }
    }

    async fn defer(&self, mut env: Envelope, next: u64) -> Outcome {
        env.next_attempt_unix = next;
        if let Err(e) = self.spool.update(&env).await {
            tracing::error!(send_id = %env.send_id, error = %e, "mail spool update failed");
        }
        Outcome::Deferred
    }
}

/// The spooled recipients the server still allows, in the sender's own spelling. `None` unless
/// they are exactly the server's (canonical) set, and at least one: the server meters that set, and
/// with no explicit recipient the provider would read them from the headers.
fn allowed(spooled: &[String], server: &[String]) -> Option<Vec<String>> {
    let keep: Vec<String> = spooled
        .iter()
        .filter(|r| canonical_address(r).is_some_and(|c| server.contains(&c)))
        .cloned()
        .collect();
    (!keep.is_empty() && keep.len() == server.len()).then_some(keep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(created: u64) -> Envelope {
        Envelope {
            send_id: "snd_1".into(),
            project_id: "p".into(),
            provider_tenant: "t".into(),
            configuration_set: "t".into(),
            msg_id: "msg_1".into(),
            from: "a@b.example".into(),
            recipients: vec![],
            size: 1,
            created_unix: created,
            attempts: 0,
            next_attempt_unix: created,
            submitted: None,
            failed: None,
        }
    }

    #[test]
    fn backoff_doubles_from_30s_to_an_hour() {
        let got: Vec<u64> = (1..=9).map(backoff).collect();
        assert_eq!(got, [30, 60, 120, 240, 480, 960, 1920, 3600, 3600]);
        assert_eq!(backoff(0), 30);
        assert_eq!(backoff(u32::MAX), 3600);
    }

    #[test]
    fn only_the_servers_exact_set_is_submitted() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let spooled = v(&["Ann@Ex.example", "bob@ex.example"]);
        let both = v(&["ann@ex.example", "bob@ex.example"]);
        assert_eq!(allowed(&spooled, &both), Some(spooled.clone()));
        assert_eq!(allowed(&spooled, &both[..1]), Some(v(&["Ann@Ex.example"])));
        assert_eq!(allowed(&spooled, &[]), None);
        assert_eq!(allowed(&spooled, &v(&["eve@ex.example"])), None);
        let extra = v(&["ann@ex.example", "eve@ex.example"]);
        assert_eq!(allowed(&spooled, &extra), None);
    }

    #[test]
    fn schedule_never_passes_the_horizon() {
        let e = env(1000);
        assert_eq!(schedule(&e, 2000, 30), 2030);
        let end = 1000 + HORIZON_SECS;
        assert_eq!(schedule(&e, end - 10, 3600), end);
        assert_eq!(schedule(&e, u64::MAX, 30), end);
    }
}
