//! SES events in (§4(e), P0-MAIL-9), pulled from our own SQS queue: SES → our SNS topic → the
//! queue (raw delivery off, so each body is the signed SNS envelope) → [`Poller`] → the server.
//!
//! There is no public endpoint. A push endpoint has to do expensive work (a cert fetch, an RSA
//! verify, a server call) for anyone who posts to it, and limits alone couldn't keep junk from
//! making SNS give up on real events (bounces and complaints lost, the reputation gate dodged).
//! Pulling means only what our topic put in our queue is ever looked at, and a message that
//! can't be handled now simply waits in the queue.
//!
//! Each message's outcome ([`handle`]):
//!
//! | What happened | Outcome | Queue action |
//! |---|---|---|
//! | Applied or already applied | done | `DeleteMessage` |
//! | SES's topic-setup notice ([`crate::sns::SES_TOPIC_VALIDATED`]) or an event type we ignore | done | `DeleteMessage` |
//! | No send has its provider id (`Unknown`): the event may have beaten the edge's `submitted` | unmatched | held, asked again after 30 s, then 2 min; on the 3rd such answer `DeleteMessage` with a `warn!` |
//! | Server unreachable, 5xx or no answer in [`HANDLE_TIMEOUT`]; signing cert couldn't be fetched | retry | held ([`Poller`]): hidden, renewed, retried every round; past its project's share of the hand, parked (hidden for the rest of its hold) |
//! | Signature, topic, cert or freshness check failed; not an SES event we can read; server 4xx (`Final`) | poison | none: `error!` with the SNS `MessageId` |
//!
//! Poison is never deleted: it comes back after the queue's visibility timeout, and after
//! `maxReceiveCount` (5) receives the redrive policy moves it to the dead-letter queue, where the
//! operator sees it. A retried event doesn't double-apply: the server records the SNS `MessageId`
//! in the transaction that applies it (and only then, so an unmatched one can come back).
//!
//! **Receives are the scarce thing.** Every receive counts toward the five, so our own outage
//! must not spend them. A batch is received hidden for [`IN_HAND_SECS`] and handled
//! [`CHUNK`] at a time (each message at most [`HANDLE_TIMEOUT`]). What fails for our own
//! reasons, and what the server matched to no send yet, stays *in hand*: the poller keeps it
//! hidden, renewing its visibility before every step, and tries it again (a failure every round,
//! an unmatched one after its wait). SQS lets one receive stay in flight 12 h, so a message is
//! held up to [`HOLD_MAX`] per receive: five receives ride out ~55 h of outage before the
//! dead-letter queue. What a whole outage leaves unreceived waits in the queue for its retention
//! ([`crate::sns::EVENTS_QUEUE_RETENTION_SECS`], 14 days, SQS's longest): an outage of our side
//! longer than that loses it, so the queue's age alarm must page well before (§4(f) of the design).
//! A message that keeps failing for our own reasons is backed off on its own
//! ([`retry_wait`]), so a server that answers but fails some events isn't asked about them every
//! round. The unmatched grace counts the
//! server's answers, not receives, so receives spent elsewhere (an edge restart) never cut it
//! short; a restart, or parking, only starts the count again.
//!
//! **No project holds up another's.** The hand ([`HELD_MAX`]) is shared by project (the event's
//! SES tenant): retries go round-robin by project, and past [`HELD_MAX`] the project with the
//! most in hand parks its worst back in the queue, hidden for the rest of its hold, so one
//! project's stuck events cost only that project's receives while everyone else's keep flowing.
//! Only when our side looks down for everyone (two projects failing, nothing answered) does the
//! receive stop at a full hand, so a whole outage spends nothing ([`Poller`] says how).
//!
//! The freshness window ([`crate::sns::MAX_AGE_SECS`], 28 days) covers the dead-letter queue's 14
//! days plus the events queue's 14 after a redrive back to it, so a redriven event is applied however
//! late. What remains: each edge restart during an outage spends a receive on what it had in hand.

mod memory;
mod poller;
mod share;
mod sqs;

use std::time::Duration;

use async_trait::async_trait;
use jkbase_common::mail_edge::EventOutcome;
use serde_json::Value;

use crate::policy::{PolicyClient, PolicyError};
use crate::sns::{SnsVerifier, parse_ses_event};

pub use memory::MemoryQueue;
pub use poller::{
    CHUNK, HANDLE_TIMEOUT, HELD_MAX, HOLD_MAX, MUTATE_MAX, PassStats, Poller, RECEIVE_MAX,
    RENEW_AFTER, RETRY_PAUSE_MAX, RETRY_ROUND_MAX, retry_wait, unmatched_wait,
};

/// How long a received message stays hidden at a time while the poller holds it: set on the
/// receive itself and renewed once [`RENEW_AFTER`] old, so it covers the longest step between two
/// renewals with room to spare, and a crashed edge's batch comes back within minutes.
pub const IN_HAND_SECS: u32 = 300;
pub use sqs::{SqsQueue, valid_queue_url};

/// One received message.
#[derive(Debug, Clone)]
pub struct QueueMessage {
    /// The queue's own id (for the operator; not the SNS `MessageId`).
    pub id: String,
    /// What `delete` and `change_visibility` name.
    pub receipt: String,
    pub body: String,
    /// How many times it has been received, this one included.
    pub receive_count: u32,
}

/// The queue, as the poller needs it: exactly the three calls the edge's IAM user may make.
#[async_trait]
pub trait EventQueue: Send + Sync {
    /// Up to 10 messages, waiting up to 20 s for one, each hidden for [`IN_HAND_SECS`].
    async fn receive(&self) -> anyhow::Result<Vec<QueueMessage>>;
    async fn delete(&self, receipt: &str) -> anyhow::Result<()>;
    /// Hide the message for `secs` more seconds from now.
    async fn change_visibility(&self, receipt: &str, secs: u32) -> anyhow::Result<()>;
    /// [`Self::change_visibility`] for up to ten messages in one call (SQS's batch form, which
    /// the same IAM action allows); which of them it changed, in order.
    async fn change_visibility_batch(
        &self,
        receipts: &[&str],
        secs: u32,
    ) -> anyhow::Result<Vec<bool>> {
        let mut ok = Vec::with_capacity(receipts.len());
        for r in receipts {
            ok.push(self.change_visibility(r, secs).await.is_ok());
        }
        Ok(ok)
    }
}

/// What to do with a message (see the module table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// The server knows no send with its provider id (yet): try a couple more times.
    Unmatched,
    /// Our side couldn't finish now; it may succeed later.
    Retry(String),
    /// It will never succeed as it is.
    Poison(String),
}

/// What [`handle`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handled {
    pub outcome: Outcome,
    /// Its share key ([`Poller`]), once the envelope verified; `None` if it couldn't be.
    pub key: Option<String>,
    /// The server gave an answer (any but a retryable failure): our side is up, for this event.
    pub answered: bool,
}

/// Authenticate one SNS envelope and report its event, all within `within`. Never panics on
/// hostile input.
pub async fn handle(
    verifier: &SnsVerifier,
    policy: &dyn PolicyClient,
    body: &[u8],
    now_unix: u64,
    within: Duration,
) -> Handled {
    let deadline = tokio::time::Instant::now() + within;
    let done = |outcome, key| Handled {
        outcome,
        key,
        answered: false,
    };
    let late = || Outcome::Retry("no answer in time".into());
    let n = match tokio::time::timeout_at(deadline, verifier.verify(body, now_unix)).await {
        Err(_) => return done(late(), None),
        Ok(Ok(n)) => n,
        Ok(Err(e)) if e.is_transient() => return done(Outcome::Retry(e.to_string()), None),
        // The error names the failed check, never a field's value.
        Ok(Err(e)) => return done(Outcome::Poison(e.to_string()), None),
    };
    // Known before the server is asked, so a hung answer still counts against its own share.
    let key = Some(share::share_key(&n.message));
    let ev = match parse_ses_event(&n.message_id, &n.message) {
        Ok(Some(ev)) => ev,
        Ok(None) => return done(Outcome::Done, key),
        // Signed by AWS for our topic, yet not an event we can read: if SES changed its format,
        // real bounces and complaints are being lost. Loud, for the operator.
        Err(e) => return done(Outcome::Poison(e.to_string()), key),
    };
    let outcome = match tokio::time::timeout_at(deadline, policy.event(&ev)).await {
        Err(_) => return done(late(), key),
        Ok(Ok(EventOutcome::Unknown)) => Outcome::Unmatched,
        Ok(Ok(outcome)) => {
            tracing::info!(?outcome, "SES event reported");
            Outcome::Done
        }
        Ok(Err(e @ PolicyError::Final(_))) => Outcome::Poison(e.to_string()),
        Ok(Err(e @ PolicyError::Retryable(_))) => return done(Outcome::Retry(e.to_string()), key),
    };
    Handled {
        outcome,
        key,
        answered: true,
    }
}

/// The envelope's `MessageId`, for logs, if it is a plain short token (it may be unverified).
pub(crate) fn sns_message_id(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("MessageId")?.as_str().map(str::to_owned))
        .filter(|id| id.len() <= 128 && id.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or_else(|| "?".into())
}
