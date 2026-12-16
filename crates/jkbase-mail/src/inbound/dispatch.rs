//! After `250`: report each spooled message to the server, then deliver its copies.
//!
//! A message is reported (`/v1/inbound/accepted`, idempotent) before any copy goes out, so the
//! server meters and counts it once whatever happens later. A `409` there means the server won't
//! take it (a recipient's domain changed hands between RCPT and now): the whole message is
//! dropped. Then each copy that is due is handed over (`/v1/inbound/deliver`), a few at a time:
//! delivered or never deliverable → the copy is done; retry → backoff, until the copy has been
//! waiting [`INBOUND_RETRY_WINDOW_SECS`], when it's reported failed and dropped. Nothing bounces.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, AcceptedReport, DeliverMeta, DeliverResponse, INBOUND_RETRY_WINDOW_SECS,
    InboundFailedReport,
};
use tokio::sync::{Notify, watch};

use super::policy::InboundPolicy;
use super::spool::{Copy, InboundEnvelope, InboundSpool};
use crate::now_unix;
use crate::policy::PolicyError;

/// Copies handed over at once. Each holds its message in memory and a server slot.
const CONCURRENCY: usize = 4;
/// With nothing due, look again this often (a wake comes sooner on each accept).
const IDLE: Duration = Duration::from_secs(30);

/// Seconds to wait after the `attempts`-th failed try: 1 min doubling, capped at 1 h.
pub fn backoff(attempts: u32) -> u64 {
    60u64.saturating_mul(1 << attempts.min(6)).min(3600)
}

pub struct Dispatcher {
    spool: Arc<InboundSpool>,
    policy: Arc<dyn InboundPolicy>,
    wake: Arc<Notify>,
}

/// What one copy's try came to.
enum Done {
    /// Delivered, or never deliverable: remove the copy.
    Finish,
    /// Try again at this time.
    Later(u64),
    /// The server can't be reached: leave the copy as it is for the next pass.
    Unchanged,
}

impl Dispatcher {
    pub fn new(
        spool: Arc<InboundSpool>,
        policy: Arc<dyn InboundPolicy>,
        wake: Arc<Notify>,
    ) -> Self {
        Self {
            spool,
            policy,
            wake,
        }
    }

    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        loop {
            if *stop.borrow() {
                return;
            }
            let next = self.pass().await;
            let wait = next.map_or(IDLE, |t| {
                Duration::from_secs(t.saturating_sub(now_unix()).max(1)).min(IDLE)
            });
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
                _ = stop.changed() => {}
            }
        }
    }

    /// One pass over the spool. Returns the earliest time a copy is due next.
    pub async fn pass(&self) -> Option<u64> {
        let all = match self.spool.all().await {
            Ok(a) => a,
            Err(e) => {
                tracing::error!(error = %e, "inbound dispatch: reading the spool failed");
                return None;
            }
        };
        let mut next: Option<u64> = None;
        for env in all {
            let Some(env) = self.report(env).await else {
                continue;
            };
            if !env.reported {
                next = Some(next.map_or(now_unix() + 60, |n| n.min(now_unix() + 60)));
                continue;
            }
            if let Some(t) = self.deliver_due(env).await {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
        }
        next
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
        match self.policy.accepted(&report).await {
            Ok(()) => {
                env.reported = true;
                if let Err(e) = self.spool.update(&env).await {
                    tracing::error!(in_id = %env.in_id, error = %e, "inbound: marking reported failed");
                    env.reported = false;
                }
                Some(env)
            }
            Err(PolicyError::Final(code)) => {
                tracing::warn!(in_id = %env.in_id, code, "inbound: server refused the message; dropped");
                if let Err(e) = self.spool.drop_message(&env).await {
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

    /// Hand over every due copy of one message. Returns when the earliest left is due.
    async fn deliver_due(&self, env: InboundEnvelope) -> Option<u64> {
        let now = now_unix();
        let due: Vec<Copy> = env
            .copies
            .iter()
            .filter(|c| c.next_attempt_unix <= now)
            .cloned()
            .collect();
        let mut later: Option<u64> = env
            .copies
            .iter()
            .filter(|c| c.next_attempt_unix > now)
            .map(|c| c.next_attempt_unix)
            .min();
        if due.is_empty() {
            return later;
        }
        let body = match self.spool.read_body(&env.in_id).await {
            Ok(b) => Arc::new(b),
            Err(e) => {
                tracing::error!(in_id = %env.in_id, error = %e, "inbound: body unreadable");
                return Some(now + 60);
            }
        };
        let env_ref = &env;
        let results: Vec<(Copy, Done)> = futures_util::stream::iter(due)
            .map(|c| {
                let body = body.clone();
                async move {
                    let d = self.try_copy(env_ref, &c, &body).await;
                    (c, d)
                }
            })
            .buffer_unordered(CONCURRENCY)
            .collect()
            .await;
        // Apply the outcomes one after another to the envelope as it stands.
        let mut cur = Some(env.clone());
        for (c, d) in results {
            let Some(e) = cur.take() else { break };
            cur = match d {
                Done::Finish => match self
                    .spool
                    .finish_copy(&e, &c.project_id, &c.recipient)
                    .await
                {
                    Ok(n) => n,
                    Err(err) => {
                        tracing::error!(in_id = %e.in_id, error = %err, "inbound: settling a copy failed");
                        Some(e)
                    }
                },
                Done::Later(at) => {
                    let mut n = e.clone();
                    if let Some(x) = n
                        .copies
                        .iter_mut()
                        .find(|x| x.project_id == c.project_id && x.recipient == c.recipient)
                    {
                        x.attempts = x.attempts.saturating_add(1);
                        x.next_attempt_unix = at;
                    }
                    later = Some(later.map_or(at, |l| l.min(at)));
                    match self.spool.update(&n).await {
                        Ok(()) => Some(n),
                        Err(err) => {
                            tracing::error!(in_id = %e.in_id, error = %err, "inbound: rescheduling failed");
                            Some(e)
                        }
                    }
                }
                Done::Unchanged => {
                    let at = now + 60;
                    later = Some(later.map_or(at, |l| l.min(at)));
                    Some(e)
                }
            };
        }
        later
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
        let reason = match self.policy.deliver(&meta, body).await {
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
        let now = now_unix();
        if now >= env.received_unix + INBOUND_RETRY_WINDOW_SECS {
            let report = InboundFailedReport {
                in_id: env.in_id.clone(),
                project_id: c.project_id.clone(),
                recipient: c.recipient.clone(),
                reason: "retry window expired".into(),
            };
            return match self.policy.failed(&report).await {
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
mod tests {
    use super::backoff;

    #[test]
    fn backoff_doubles_to_an_hour() {
        assert_eq!(backoff(0), 60);
        assert_eq!(backoff(1), 120);
        assert_eq!(backoff(5), 1920);
        assert_eq!(backoff(6), 3600);
        assert_eq!(backoff(40), 3600);
    }
}
