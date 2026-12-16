//! Inbound mail (M4): the [`Handler`] the `:25` MX runs, and what happens after `250`.
//!
//! - **RCPT** ([`InboundHandler::rcpt`]): the server decides each recipient over the edge socket
//!   (domain → project → the project's `[mail.inbound]` rules, the daily cap). A recipient we
//!   won't take is refused here, `550` or `452`, never accepted and bounced later (P0-MAIL-3: no
//!   backscatter). The host and project spool ceilings answer `452` here too.
//! - **DATA** ([`InboundHandler::data`]): header limits, forged `Authentication-Results` out,
//!   SPF/DKIM/DMARC/ARC ([`auth`]), DMARC reject → `550`, our `Received` and
//!   `Authentication-Results` on top, then the spool ([`spool`]) fsyncs it and only then `250`.
//! - **After** ([`dispatch`]): the server records the message (metering, the daily count), then
//!   each recipient's copy is handed to it to sign and POST into the project's app, with retries
//!   for three days. Nothing is ever bounced: what's never deliverable is dropped and logged.

pub mod auth;
pub mod dispatch;
pub mod mx;
pub mod policy;
pub mod schedule;
pub mod spool;

use std::sync::Arc;

use async_trait::async_trait;
use jkbase_common::mail_inbound::{RcptDefer, RcptReject, RcptResponse, sha256_hex};
use tokio::sync::Notify;

use self::auth::{Authenticator, Verdict, check_headers, strip_our_results, unfold};
use self::policy::InboundPolicy;
use self::spool::{Copy, InboundEnvelope, InboundSpool, InboundSpoolError, new_in_id};
use crate::smtp::{Envelope, Handler, Reply, SessionInfo};
use crate::spool_budget::SpoolBudget;

/// What RCPT learned about an accepted recipient.
#[derive(Debug, Clone)]
pub struct Accepted {
    pub project_id: String,
    /// The project's owner, as the server named it (`""` from an older server).
    pub tenant: String,
    pub max_size: u64,
    pub queued_bytes_max: u64,
}

pub struct InboundHandler {
    /// Our name: the banner, the authserv-id, `Received: by`.
    hostname: String,
    policy: Arc<dyn InboundPolicy>,
    auth: Arc<dyn Authenticator>,
    spool: Arc<InboundSpool>,
    budget: Arc<SpoolBudget>,
    /// Woken after each accept, so the dispatcher reports and delivers at once.
    wake: Arc<Notify>,
}

impl InboundHandler {
    pub fn new(
        hostname: impl Into<String>,
        policy: Arc<dyn InboundPolicy>,
        auth: Arc<dyn Authenticator>,
        spool: Arc<InboundSpool>,
        budget: Arc<SpoolBudget>,
        wake: Arc<Notify>,
    ) -> Self {
        Self {
            hostname: hostname.into(),
            policy,
            auth,
            spool,
            budget,
            wake,
        }
    }
}

/// The `Received` field we prepend (RFC 5321 §4.4). The peer's EHLO name is its claim, so it's
/// reduced to the characters a domain or address literal can hold.
fn received(
    info: &SessionInfo,
    by: &str,
    in_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let helo: String = info
        .helo
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':'))
        .take(255)
        .collect();
    let with = match (info.esmtp, info.tls) {
        (true, true) => "ESMTPS",
        (true, false) => "ESMTP",
        (false, _) => "SMTP",
    };
    // RFC 5321 §4.1.3 address literals.
    let ip = match info.peer {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("IPv6:{v6}"),
    };
    format!(
        "Received: from {helo} ([{ip}])\r\n\tby {by} with {with} id {in_id};\r\n\t{date}\r\n",
        date = now.to_rfc2822(),
    )
}

#[async_trait]
impl Handler for InboundHandler {
    type Rcpt = Accepted;
    type Conn = ();

    async fn rcpt(
        &self,
        _conn: &(),
        _info: &SessionInfo,
        _env: &Envelope<Accepted>,
        to: &str,
    ) -> Result<Accepted, Reply> {
        if self.budget.host_full() {
            return Err(Reply::new(452, "4.3.1", "insufficient system storage"));
        }
        let answer = match self.policy.rcpt(to).await {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(error = %e, "inbound: rcpt check failed");
                return Err(Reply::new(451, "4.3.0", "temporary failure; try again"));
            }
        };
        match answer {
            RcptResponse::Accept {
                project_id,
                max_size,
                queued_bytes_max,
                tenant,
                ..
            } => {
                if self.budget.project(&project_id) >= queued_bytes_max {
                    return Err(Reply::new(452, "4.2.2", "mailbox full; try later"));
                }
                Ok(Accepted {
                    project_id,
                    tenant,
                    max_size,
                    queued_bytes_max,
                })
            }
            RcptResponse::Reject { reason } => Err(match reason {
                RcptReject::UnknownDomain => Reply::new(550, "5.7.1", "relay not permitted"),
                RcptReject::UnknownRecipient => Reply::new(550, "5.1.1", "no such recipient"),
                RcptReject::BadAddress => Reply::new(553, "5.1.3", "bad recipient address"),
            }),
            RcptResponse::Defer { reason } => Err(match reason {
                RcptDefer::DailyCap => Reply::new(452, "4.2.2", "recipient over quota; try later"),
                RcptDefer::Unavailable => {
                    Reply::new(452, "4.3.0", "recipient unavailable; try later")
                }
            }),
        }
    }

    fn max_size(&self, _conn: &(), env: &Envelope<Accepted>, advertised: u64) -> u64 {
        env.recipients
            .iter()
            .map(|(_, a)| a.max_size)
            .fold(advertised, u64::min)
    }

    async fn data(
        &self,
        _conn: &mut (),
        info: &SessionInfo,
        env: Envelope<Accepted>,
        message: Vec<u8>,
    ) -> Reply {
        if let Err(why) = check_headers(&message) {
            return Reply::new(552, "5.3.4", why);
        }
        // The session reserved twice the message for this: the stripped copy is made while the
        // received one is alive, then the received one goes.
        let stripped = strip_our_results(&message, &self.hostname);
        drop(message);
        let outcome = self
            .auth
            .check(info.peer, &info.helo, &env.from, &stripped)
            .await;
        match outcome.verdict {
            Verdict::Accept => {}
            Verdict::Reject(why) => return Reply::new(550, "5.7.1", why),
            Verdict::Defer(why) => return Reply::new(451, "4.7.0", why),
        }
        let in_id = new_in_id();
        let now = chrono::Utc::now();
        let mut head = received(info, &self.hostname, &in_id, now);
        head.push_str("Authentication-Results: ");
        head.push_str(&outcome.results);
        head.push_str("\r\n");
        // In place: `strip_our_results` left capacity for these fields.
        let mut full = stripped;
        full.splice(0..0, head.into_bytes());

        let mut projects: Vec<(&str, u64)> = Vec::new();
        for (_, a) in &env.recipients {
            if !projects.iter().any(|(p, _)| *p == a.project_id) {
                projects.push((&a.project_id, a.queued_bytes_max));
            }
        }
        let size = full.len() as u64;
        let received_unix = now.timestamp().max(0) as u64;
        let envelope = InboundEnvelope {
            in_id: in_id.clone(),
            envelope_from: env.from.clone(),
            remote_ip: info.peer.to_string(),
            received_unix,
            auth_results: unfold(&outcome.results),
            size,
            sha256: sha256_hex(&full),
            reported: false,
            copies: env
                .recipients
                .iter()
                .map(|(to, a)| Copy {
                    project_id: a.project_id.clone(),
                    tenant: a.tenant.clone(),
                    recipient: to.clone(),
                    attempts: 0,
                    next_attempt_unix: received_unix,
                })
                .collect(),
        };
        match self.spool.accept(envelope, &projects, full).await {
            Ok(()) => {
                self.wake.notify_one();
                tracing::info!(%in_id, peer = %info.peer, size, recipients = env.recipients.len(),
                    "inbound: accepted");
                Reply::new(250, "2.0.0", format!("queued as {in_id}"))
            }
            Err(InboundSpoolError::HostFull) => {
                Reply::new(452, "4.3.1", "insufficient system storage")
            }
            Err(InboundSpoolError::ProjectFull(_)) => {
                Reply::new(452, "4.2.2", "mailbox full; try later")
            }
            Err(InboundSpoolError::Io(e)) => {
                tracing::error!(error = %e, "inbound: spool write failed");
                Reply::new(451, "4.3.0", "temporary failure; try again")
            }
        }
    }
}
