//! One try at one mailbox's copy, and what comes of it.
//!
//! **What ends a copy**: the server's word that it is delivered, deleted or purged, or, of a copy
//! offered as lost, that its loss is on record. **Nothing else does**: no refusal, no other answer or
//! none, no age.
//!
//! **A copy waits longer each time only for what is known against it.** While its mail VM wakes, is down
//! or is busy, the VM as a whole is asked once in [`VM_WAIT`], so its mail goes soon after it is back.
//!
//! When a message counts as lost: [`super::body`].

use std::time::Duration;

use jkbase_common::mail_inbound::{DeliverMeta, DeliverResponse};
use tokio::time::Instant;

use super::body::Message;
use super::dispatch::{MailboxDispatcher, SELDOM};
use super::slots::Claim;
use super::spool::{MailboxCopy, MailboxEnvelope, mailbox_key};
use super::upload::Spooled;
use crate::inbound::dispatch::backoff;
use crate::inbound::schedule::{FAST_FAIL, FAULT_REST, Outcome, SERVER_REST, Server, rest_for};
use crate::now_unix;
use crate::policy::PolicyError;

/// Between two copies offered to a mail VM that can't take any now, whatever that is about.
pub(super) const VM_WAIT: Duration = Duration::from_secs(60);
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
    /// Its VM's trouble: no try of its own.
    Soon,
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
                tracing::error!(in_id = %id, error = %e, "inbound: noting what is wrong with a body failed");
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
            Done::Soon => {
                let at = now_unix() + VM_WAIT.as_secs();
                (
                    spool.keep_copy_soon(id, &mailbox, at).await,
                    Outcome::requeue(at, rest.max(VM_WAIT), server),
                )
            }
        };
        match stored {
            Ok(()) => out,
            Err(e) => {
                tracing::error!(in_id = %id, error = %e, "inbound: settling a mailbox's copy failed");
                Outcome::requeue(claim.at, rest.max(FAULT_REST), server)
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
        let mut sha256 = env.sha256.clone();
        let message = match message {
            None => None,
            Some(as_spooled) => match self.with_own_ids(env, c).await {
                None => Some(as_spooled),
                Some((message, its)) => {
                    sha256 = its;
                    Some(message)
                }
            },
        };
        let meta = DeliverMeta {
            in_id: env.in_id.clone(),
            project_id: c.project_id.clone(),
            recipient: c.recipients.first().cloned().unwrap_or_default(),
            envelope_from: env.envelope_from.clone(),
            auth_results: env.auth_results.clone(),
            remote_ip: env.remote_ip.clone(),
            body_sha256: sha256,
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
            Ok(DeliverResponse::Retry { reason, soon: true }) => {
                tracing::info!(%in_id, %mailbox, %reason, "inbound: a mail VM takes nothing now");
                return (Done::Soon, Server::Answered);
            }
            Ok(DeliverResponse::Retry { reason, .. }) => {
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
                if let Some(at) = self.doubt(env).await {
                    return (Done::Keep { at, aside: None }, Server::Silent);
                }
                (wait, None, Server::Silent)
            }
            Err(PolicyError::Final(code)) => {
                tracing::error!(%in_id, %mailbox, code, lost,
                    "inbound: the server refused a mailbox's copy; kept");
                if !lost && let Some(at) = self.doubt(env).await {
                    return (Done::Keep { at, aside: None }, Server::Answered);
                }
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
