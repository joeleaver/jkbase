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
//! | Applied, already applied, or no send has its provider id (`Unknown`) | done | `DeleteMessage` |
//! | SES's topic-setup notice ([`crate::sns::SES_TOPIC_VALIDATED`]) or an event type we ignore | done | `DeleteMessage` |
//! | Server unreachable or 5xx; signing cert couldn't be fetched | retry | visibility → [`retry_visibility`] |
//! | Signature, topic, cert or freshness check failed; not an SES event we can read; server 4xx (`Final`) | poison | none: `error!` with the SNS `MessageId` |
//!
//! Poison is never deleted: it comes back after the queue's visibility timeout, and after
//! `maxReceiveCount` (5) receives the redrive policy moves it to the dead-letter queue, where the
//! operator sees it. A retried event doesn't double-apply: the server records the SNS `MessageId`
//! in the transaction that applies it.

mod memory;
mod poller;
mod sqs;

use async_trait::async_trait;
use serde_json::Value;

use crate::policy::{PolicyClient, PolicyError};
use crate::sns::{SnsVerifier, parse_ses_event};

pub use memory::MemoryQueue;
pub use poller::{PassStats, Poller, RETRY_PAUSE_MAX, retry_visibility};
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
    /// Up to 10 messages, waiting up to 20 s for one.
    async fn receive(&self) -> anyhow::Result<Vec<QueueMessage>>;
    async fn delete(&self, receipt: &str) -> anyhow::Result<()>;
    /// Hide the message for `secs` more seconds from now.
    async fn change_visibility(&self, receipt: &str, secs: u32) -> anyhow::Result<()>;
}

/// What to do with a message (see the module table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// Our side couldn't finish now; it may succeed later.
    Retry(String),
    /// It will never succeed as it is.
    Poison(String),
}

/// Authenticate one SNS envelope and report its event. Never panics on hostile input.
pub async fn handle(
    verifier: &SnsVerifier,
    policy: &dyn PolicyClient,
    body: &[u8],
    now_unix: u64,
) -> Outcome {
    let n = match verifier.verify(body, now_unix).await {
        Ok(n) => n,
        Err(e) if e.is_transient() => return Outcome::Retry(e.to_string()),
        // The error names the failed check, never a field's value.
        Err(e) => return Outcome::Poison(e.to_string()),
    };
    let ev = match parse_ses_event(&n.message_id, &n.message) {
        Ok(Some(ev)) => ev,
        Ok(None) => return Outcome::Done,
        // Signed by AWS for our topic, yet not an event we can read: if SES changed its format,
        // real bounces and complaints are being lost. Loud, for the operator.
        Err(e) => return Outcome::Poison(e.to_string()),
    };
    match policy.event(&ev).await {
        Ok(outcome) => {
            tracing::info!(?outcome, "SES event reported");
            Outcome::Done
        }
        Err(e @ PolicyError::Final(_)) => Outcome::Poison(e.to_string()),
        Err(e @ PolicyError::Retryable(_)) => Outcome::Retry(e.to_string()),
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
