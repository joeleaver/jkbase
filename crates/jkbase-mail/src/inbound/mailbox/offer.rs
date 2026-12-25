//! One try at one mailbox's copy, and what comes of it.
//!
//! **What ends a copy**: the server's word that it is delivered, deleted or purged, or, of a copy
//! offered as lost, that its loss is on record. **Nothing else does**: no refusal, no other answer or
//! none, no age.
//!
//! **A copy is offered as lost** once its body's file has been missing for [`LOST_AFTER`] and still
//! is, in a spool that is otherwise there. A disk that isn't mounted, or can't be read, comes back.
//! If the file does, the copy goes as any other.

use std::time::Duration;

use jkbase_common::mail_inbound::{DeliverMeta, DeliverResponse};
use tokio::time::Instant;

use super::dispatch::{MailboxDispatcher, SELDOM};
use super::slots::Claim;
use super::spool::{MailboxCopy, MailboxEnvelope, mailbox_key};
use super::upload::Spooled;
use crate::inbound::dispatch::backoff;
use crate::inbound::schedule::{FAST_FAIL, FAULT_REST, Outcome, SERVER_REST, Server, rest_for};
use crate::inbound::spool::InboundSpoolError;
use crate::now_unix;
use crate::policy::PolicyError;

/// How long after it was first missed a body that is missing still is taken for lost.
pub(super) const LOST_AFTER: u64 = 3600;
/// Longest wait after a try that the server didn't answer: its trouble, over sooner than a mail
/// server's.
const UNANSWERED_MAX: u64 = 300;

/// What a try came to.
enum Done {
    Drop,
    /// Due again at `at`; `aside`: what the server said of its being set aside, if it did.
    Keep {
        at: u64,
        aside: Option<bool>,
    },
}

/// What there is of a copy's message.
enum Message {
    Whole(Spooled),
    Lost,
    /// Missing, or unreadable, but not known to be lost: look again then.
    NotNow(u64),
}

impl MailboxDispatcher {
    /// Try the claimed copy and settle it in the spool.
    pub(super) async fn attempt(&self, claim: &Claim) -> Outcome {
        let began = Instant::now();
        let spool = &self.inner.spool;
        let (id, mailbox) = (&claim.in_id, mailbox_key(&claim.mailbox));
        if !spool.takes_mail() {
            // The answer couldn't be noted, so the copy would be offered over and over.
            return Outcome::requeue(claim.at, FAULT_REST, Server::Silent);
        }
        let env = match spool.get(id).await {
            Ok(Some(env)) => env,
            Ok(None) => return Outcome::settled(Server::Silent),
            Err(e) => {
                tracing::error!(in_id = %id, error = %e, "inbound: mailbox envelope unreadable");
                return Outcome::requeue(claim.at, FAULT_REST, Server::Silent);
            }
        };
        let Some(c) = env.copies.iter().find(|c| c.mailbox == claim.mailbox) else {
            return Outcome::settled(Server::Silent);
        };
        let (done, server) = match self.message(&env, c).await {
            Ok(Message::Whole(m)) => self.offer(&env, c, Some(m)).await,
            Ok(Message::Lost) => self.offer(&env, c, None).await,
            // Not the other mail's trouble: no rest.
            Ok(Message::NotNow(at)) => (Done::Keep { at, aside: None }, Server::Silent),
            Err(e) => {
                tracing::error!(in_id = %id, error = %e, "inbound: noting a missing body failed");
                return Outcome::requeue(claim.at, FAULT_REST, Server::Silent);
            }
        };
        let held = began.elapsed();
        // Fast: the server's trouble, so the gate closes and this tenant steps back. Slow: a hang
        // the mail server may have caused, so only that one rests.
        let (server, floor) = match server {
            Server::Down if held < FAST_FAIL => (Server::Down, SERVER_REST),
            Server::Down => (Server::Silent, Duration::ZERO),
            other => (other, Duration::ZERO),
        };
        let rest = rest_for(held).max(floor);
        let (stored, out) = match done {
            Done::Drop => (
                spool.finish_copy(id, &mailbox).await,
                Outcome::settled(server),
            ),
            Done::Keep { at, aside } => (
                spool.keep_copy(id, &mailbox, at, aside).await,
                Outcome::requeue(at, rest, server),
            ),
        };
        match stored {
            Ok(()) => out,
            Err(e) => {
                tracing::error!(in_id = %id, error = %e, "inbound: settling a mailbox's copy failed");
                Outcome::requeue(claim.at, rest.max(FAULT_REST), server)
            }
        }
    }

    /// The copy's message, with a note in its envelope if its file is missing or back.
    async fn message(
        &self,
        env: &MailboxEnvelope,
        c: &MailboxCopy,
    ) -> Result<Message, InboundSpoolError> {
        let spool = &self.inner.spool;
        let (in_id, mailbox) = (&env.in_id, &c.mailbox.mailbox_id);
        let now = now_unix();
        match spool.open_body(in_id, env.size).await {
            Ok(Some(m)) => {
                if env.body_missing_since.is_some() {
                    tracing::info!(%in_id, "inbound: a mailbox's missing message is back");
                    spool.body_missing(in_id, None).await?;
                }
                Ok(Message::Whole(m))
            }
            Ok(None) => {
                // One from a clock that was wrong says nothing.
                let since = env.body_missing_since.filter(|s| *s <= now);
                if since.is_some_and(|s| now - s >= LOST_AFTER) {
                    return Ok(Message::Lost);
                }
                tracing::error!(%in_id, %mailbox, "inbound: a mailbox's message is missing");
                if since.is_none() {
                    spool.body_missing(in_id, Some(now)).await?;
                }
                Ok(Message::NotNow(since.unwrap_or(now) + LOST_AFTER))
            }
            Err(e) => {
                tracing::error!(%in_id, %mailbox, error = %e,
                    "inbound: a mailbox's message can't be read; kept");
                Ok(Message::NotNow(now + backoff(c.attempts)))
            }
        }
    }

    /// Offer the copy, or the word that its message is lost.
    async fn offer(
        &self,
        env: &MailboxEnvelope,
        c: &MailboxCopy,
        message: Option<Spooled>,
    ) -> (Done, Server) {
        let lost = message.is_none();
        let meta = DeliverMeta {
            in_id: env.in_id.clone(),
            project_id: c.project_id.clone(),
            recipient: c.recipients.first().cloned().unwrap_or_default(),
            envelope_from: env.envelope_from.clone(),
            auth_results: env.auth_results.clone(),
            remote_ip: env.remote_ip.clone(),
            body_sha256: env.sha256.clone(),
            mailbox: Some(c.mailbox.clone()),
            body_lost: lost,
        };
        let (in_id, mailbox) = (&env.in_id, &c.mailbox.mailbox_id);
        let trouble = message.as_ref().map(Spooled::trouble);
        let answer = match message {
            Some(m) => self.inner.policy.deliver_spooled(&meta, m).await,
            None => self.inner.policy.deliver(&meta, &[]).await,
        };
        let trouble = trouble.as_ref().and_then(|t| t.get());
        // There is nothing left to be in time with.
        let wait = if lost { SELDOM } else { backoff(c.attempts) };
        let (wait, aside, server) = match answer {
            Ok(
                end @ (DeliverResponse::Delivered
                | DeliverResponse::Deleted
                | DeliverResponse::Purged),
            ) => {
                tracing::info!(%in_id, %mailbox, ?end, "inbound: a mailbox's copy is done");
                return (Done::Drop, Server::Answered);
            }
            Ok(DeliverResponse::Lost) if lost => {
                tracing::error!(%in_id, %mailbox, "inbound: a mailbox's message was lost; on record");
                return (Done::Drop, Server::Answered);
            }
            Ok(DeliverResponse::SetAside) => (SELDOM, Some(true), Server::Answered),
            Ok(DeliverResponse::Retry { reason }) => {
                tracing::info!(%in_id, %mailbox, %reason, attempts = c.attempts,
                    "inbound: mailbox delivery deferred");
                (wait, Some(false), Server::Answered)
            }
            Ok(DeliverResponse::Hold { reason }) => {
                tracing::error!(%in_id, %mailbox, %reason,
                    "inbound: the server doesn't know a mailbox's copy; kept");
                (wait, None, Server::Answered)
            }
            Ok(other @ (DeliverResponse::Failed { .. } | DeliverResponse::Lost)) => {
                tracing::error!(%in_id, %mailbox, ?other,
                    "inbound: not an answer to this mailbox's copy; kept");
                (wait, None, Server::Answered)
            }
            Err(e) if trouble.is_some() => {
                tracing::error!(%in_id, %mailbox, file = trouble, error = %e,
                    "inbound: a mailbox's message couldn't be read to its end; kept");
                (wait, None, Server::Silent)
            }
            Err(PolicyError::Final(code)) => {
                tracing::error!(%in_id, %mailbox, code, lost,
                    "inbound: the server refused a mailbox's copy; kept");
                (wait, None, Server::Answered)
            }
            // The try counts, unlike an app's: else this copy would be first again, and if it is the
            // cause, the mail behind it would never go.
            Err(PolicyError::Retryable(e)) => {
                tracing::warn!(%in_id, %mailbox, error = %e, "inbound: server unavailable");
                let wait = backoff(c.attempts).min(UNANSWERED_MAX);
                (wait, None, Server::Down)
            }
        };
        let at = now_unix() + wait;
        (Done::Keep { at, aside }, server)
    }
}
