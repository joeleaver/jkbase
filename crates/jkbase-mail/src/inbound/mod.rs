//! Inbound mail (M4): the [`Handler`] the `:25` MX runs, and what happens after `250`.
//!
//! - **RCPT** ([`InboundHandler::rcpt`]): the server decides each recipient over the edge socket
//!   (domain → project → the project's `[mail.inbound]` rules, the daily cap). A recipient we
//!   won't take is refused here, `550` or `452`, never accepted and bounced later (P0-MAIL-3: no
//!   backscatter). The host and project spool ceilings answer `452` here too.
//! - **DATA** ([`InboundHandler::data`]): header limits, forged `Authentication-Results` out,
//!   SPF/DKIM/DMARC/ARC ([`auth`]), DMARC reject → `550`, our `Received` and
//!   `Authentication-Results` on top. Then the server reserves each recipient's place in its
//!   project's daily cap (RCPT only read the count, so parallel sessions can't overshoot it),
//!   the spool ([`spool`]) fsyncs it and only then `250`. A spool failure gives the places back.
//! - **jkbase's own addresses** ([`platform`]): `u-{token}@unsub.{suffix}` and `confirm@` there,
//!   as the server names them at RCPT. Never in one transaction with a tenant's recipients
//!   (`452 4.5.3` for the later RCPT), never spooled or authenticated; applied before the `250`.
//! - **After** ([`dispatch`]): the server records the message (metering, the daily count), then
//!   each recipient's copy is handed to it to sign and POST into the project's app, with retries
//!   for three days. Nothing is ever bounced: what's never deliverable is dropped and logged.
//! - **Managed mailboxes** ([`mailbox`]) share the session and the ceilings, and nothing after them:
//!   their mail has its own transactions, headers, spool and dispatcher.

pub mod auth;
mod bodies;
pub mod dispatch;
pub mod mailbox;
pub mod mx;
mod platform;
pub mod policy;
pub mod schedule;
pub mod spool;

use std::sync::Arc;

use async_trait::async_trait;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, InboundReserveRequest, InboundReserveResponse, PlatformRcpt, RcptDefer,
    RcptReject, RcptResponse, sha256_hex, valid_envelope_from,
};
use tokio::sync::Notify;

use self::auth::{Authenticator, Verdict, check_headers, strip_our_results, unfold};
use self::mailbox::spool::MailboxSpool;
use self::mailbox::{Mailboxes, Taken};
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

/// An accepted recipient: a tenant's app, a managed mailbox, or one of jkbase's own ([`platform`]).
/// One transaction holds one kind.
#[derive(Debug, Clone)]
pub enum InboundRcpt {
    Project(Accepted),
    Mailbox(Taken),
    Platform { action: PlatformRcpt, max_size: u64 },
}

impl InboundRcpt {
    fn same_kind(&self, other: &InboundRcpt) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    fn max_size(&self) -> u64 {
        match self {
            InboundRcpt::Project(a) => a.max_size,
            // The server's limit is on the message with our headers.
            InboundRcpt::Mailbox(t) => t.max_size.saturating_sub(auth::PREPEND_ROOM as u64),
            InboundRcpt::Platform { max_size, .. } => *max_size,
        }
    }
}

/// The later RCPT of a transaction that would mix the kinds of recipient. `452` (RFC
/// 5321 §4.5.3.1.10): the sender sends the rest in a transaction of its own.
fn mixed() -> Reply {
    Reply::new(
        452,
        "4.5.3",
        "send to this recipient in a separate transaction",
    )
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
    /// `None`: this edge can't keep a mailbox's mail, so its sender does (`451`).
    mailboxes: Option<Mailboxes>,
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
            mailboxes: None,
        }
    }

    /// Take mail for managed mailboxes too, into `spool`.
    pub fn with_mailboxes(mut self, spool: Arc<MailboxSpool>) -> Self {
        self.mailboxes = Some(Mailboxes::new(spool));
        self
    }
}

impl InboundHandler {
    /// The cap is counted here, before `250`, or not at all.
    async fn reserve(&self, in_id: &str, recipients: &[(String, Accepted)]) -> Result<(), Reply> {
        let req = InboundReserveRequest {
            in_id: in_id.to_string(),
            size: None,
            recipients: recipients
                .iter()
                .map(|(to, a)| AcceptedRecipient {
                    project_id: a.project_id.clone(),
                    recipient: to.clone(),
                    mailbox: None,
                })
                .collect(),
        };
        match self.policy.reserve(&req).await {
            Ok(InboundReserveResponse::Reserved) => Ok(()),
            Ok(InboundReserveResponse::Defer {
                reason: RcptDefer::DailyCap,
            }) => Err(Reply::new(452, "4.2.2", "recipient over quota; try later")),
            Ok(InboundReserveResponse::Defer {
                reason: RcptDefer::Unavailable,
            }) => Err(Reply::new(452, "4.3.0", "recipient unavailable; try later")),
            Ok(InboundReserveResponse::Defer {
                reason: RcptDefer::MailboxFull | RcptDefer::MailboxUnavailable,
            }) => Err(mailbox::unavailable()),
            Err(e) => {
                tracing::warn!(error = %e, "inbound: reserve failed");
                // The server may have reserved and lost the answer.
                self.release(in_id).await;
                Err(Reply::new(451, "4.3.0", "temporary failure; try again"))
            }
        }
    }

    /// Best effort: a place not given back only lowers that day's cap.
    async fn release(&self, in_id: &str) {
        if let Err(e) = self.policy.release(in_id, &[]).await {
            tracing::warn!(error = %e, %in_id, "inbound: release failed");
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
    type Rcpt = InboundRcpt;
    type Conn = ();

    async fn rcpt(
        &self,
        _conn: &(),
        _info: &SessionInfo,
        env: &Envelope<InboundRcpt>,
        to: &str,
    ) -> Result<InboundRcpt, Reply> {
        let mixes = |r: &InboundRcpt| {
            let first = env.recipients.first();
            first.is_some_and(|(_, f)| !f.same_kind(r))
        };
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
                let accepted = InboundRcpt::Project(Accepted {
                    project_id: project_id.clone(),
                    tenant,
                    max_size,
                    queued_bytes_max,
                });
                if mixes(&accepted) {
                    return Err(mixed());
                }
                if self.budget.host_full() {
                    return Err(Reply::new(452, "4.3.1", "insufficient system storage"));
                }
                if self.budget.project(&project_id) >= queued_bytes_max {
                    return Err(Reply::new(452, "4.2.2", "mailbox full; try later"));
                }
                Ok(accepted)
            }
            // Spools nothing, so neither ceiling applies.
            RcptResponse::Platform { action, max_size } => {
                let accepted = InboundRcpt::Platform { action, max_size };
                if mixes(&accepted) {
                    return Err(mixed());
                }
                Ok(accepted)
            }
            RcptResponse::Mailbox {
                project_id,
                tenant,
                mailbox,
                address: _,
                max_size,
                room,
                queued_bytes_max,
                mailbox_queued_bytes_max,
            } => {
                let taken = Taken {
                    project_id,
                    tenant,
                    mailbox,
                    max_size,
                    room,
                    queued_bytes_max,
                    mailbox_queued_bytes_max,
                };
                if mixes(&InboundRcpt::Mailbox(taken.clone())) {
                    return Err(mixed());
                }
                mailbox::rcpt(self, env, taken)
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
                RcptDefer::MailboxFull => mailbox::full(),
                RcptDefer::MailboxUnavailable => mailbox::unavailable(),
            }),
        }
    }

    fn max_size(&self, _conn: &(), env: &Envelope<InboundRcpt>, advertised: u64) -> u64 {
        env.recipients
            .iter()
            .map(|(_, r)| r.max_size())
            .fold(advertised, u64::min)
    }

    async fn data(
        &self,
        _conn: &mut (),
        info: &SessionInfo,
        env: Envelope<InboundRcpt>,
        message: Vec<u8>,
    ) -> Reply {
        let mut recipients: Vec<(String, Accepted)> = Vec::with_capacity(env.recipients.len());
        let mut platform = Vec::new();
        let mut mailboxes = Vec::new();
        for (to, r) in env.recipients {
            match r {
                InboundRcpt::Project(a) => recipients.push((to, a)),
                InboundRcpt::Mailbox(t) => mailboxes.push((to, t)),
                InboundRcpt::Platform { action, .. } => platform.push(action),
            }
        }
        if !platform.is_empty() {
            // RCPT kept the kinds apart: this transaction is jkbase's alone, and its message
            // is never read.
            drop(message);
            return platform::apply(&*self.policy, info.peer, platform).await;
        }
        let from = env.from;
        if !mailboxes.is_empty() {
            return mailbox::data(self, info, from, mailboxes, message).await;
        }
        if let Err(why) = check_headers(&message) {
            return Reply::new(552, "5.3.4", why);
        }
        // What the ledger and the app's header take (the server checks it again).
        if !valid_envelope_from(&from) {
            return Reply::new(553, "5.1.7", "bad sender address");
        }
        // The session reserved twice the message for this: the stripped copy is made while the
        // received one is alive, then the received one goes.
        let stripped = strip_our_results(&message, &self.hostname);
        drop(message);
        let outcome = self
            .auth
            .check(info.peer, &info.helo, &from, &stripped)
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
        for (_, a) in &recipients {
            if !projects.iter().any(|(p, _)| *p == a.project_id) {
                projects.push((&a.project_id, a.queued_bytes_max));
            }
        }
        let size = full.len() as u64;
        let received_unix = now.timestamp().max(0) as u64;
        let envelope = InboundEnvelope {
            in_id: in_id.clone(),
            envelope_from: from,
            remote_ip: info.peer.to_string(),
            received_unix,
            auth_results: unfold(&outcome.results),
            size,
            sha256: sha256_hex(&full),
            reported: false,
            copies: recipients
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
        if let Err(r) = self.reserve(&in_id, &recipients).await {
            return r;
        }
        let accepted = self.spool.accept(envelope, &projects, full).await;
        if accepted.is_err() {
            self.release(&in_id).await;
        }
        match accepted {
            Ok(()) => {
                self.wake.notify_one();
                tracing::info!(%in_id, peer = %info.peer, size, recipients = recipients.len(),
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
