//! The delivery backend (§4(e)): the one seam to the provider. jkbase owns the API, keys, DNS,
//! suppression, metering and abuse policy; the backend only delivers.
//!
//! As built in M2 the design's single trait is split by process. Provisioning (provider tenants,
//! configuration sets, identities with the BYODKIM key, pause) runs in `jkbase-server`, which holds
//! the DKIM keys and the approval state; this sandboxed edge only ever **submits**, so its
//! credential can only send and it never sees a private key (P0-MAIL-8).

pub mod capture;
pub mod ses;

use async_trait::async_trait;

/// One message to hand off. Tenancy comes only from the server's [`Authorization`]
/// (`jkbase_common::mail_edge::Authorization`), never from the message: the raw bytes carry no
/// `X-SES-*` header (stripped by [`crate::message`]), and the provider is told the tenant and
/// configuration set through API parameters only (P0-MAIL-2).
#[derive(Debug, Clone, Copy)]
pub struct Submission<'a> {
    /// Our message id (`msg_…`), also in the `Message-ID` header.
    pub msg_id: &'a str,
    pub raw: &'a [u8],
    /// The header From addr-spec, passed as the provider's FromEmailAddress — never a different
    /// address (S1: SES rewrites the header From to it).
    pub from: &'a str,
    /// Envelope recipients, passed explicitly so the provider never reads them from headers.
    pub recipients: &'a [String],
    pub provider_tenant: &'a str,
    pub configuration_set: &'a str,
}

#[derive(Debug, thiserror::Error)]
pub enum SubmitError {
    /// Throttled, a 5xx, a network failure: retry with backoff.
    #[error("temporary: {0}")]
    Temporary(String),
    /// The provider doesn't have the sender's domain verified (yet, or for the moment). A
    /// letter waits, as its writer can do nothing about it; an app's message is refused, but for
    /// the minutes a new identity takes to verify.
    #[error("sender not verified: {0}")]
    NotVerified(String),
    /// The provider will never take this message (bad request, message refused).
    /// The string is an error code, never message content (P0-MAIL-10).
    #[error("permanent: {0}")]
    Permanent(String),
}

#[async_trait]
pub trait DeliveryBackend: Send + Sync {
    /// Hand off one message. `Ok` = accepted by the provider (not delivered), with the provider's
    /// message id, which its events will name.
    async fn submit(&self, msg: &Submission<'_>) -> Result<String, SubmitError>;
    /// The `Message-ID` (without brackets) that recipients see on the message with this id, if the
    /// provider replaces the sender's.
    fn message_id(&self, _provider_id: &str) -> Option<String> {
        None
    }
}
