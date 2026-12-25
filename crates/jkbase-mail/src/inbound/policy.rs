//! The inbound half of the edge protocol (`jkbase_common::mail_inbound`): the edge asks, the
//! server decides. Same socket and status semantics as [`crate::policy`] (2xx done, 4xx final,
//! anything else retry), on the same client.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use hyper::StatusCode;
use jkbase_common::mail_inbound::*;

use jkbase_common::mail_marketing::UnsubResponse;

use crate::marketing::MarketingClient;
use crate::policy::{PolicyError, UdsPolicyClient, classify};

/// A delivery waits on the server waking the app VM (a cold boot is seconds) and on the app's
/// answer (the server gives it 60 s), behind at most a few others.
pub const DELIVER_TIMEOUT: Duration = Duration::from_secs(90);

#[async_trait]
pub trait InboundPolicy: Send + Sync {
    /// RCPT TO: accept, refuse (`550`) or defer (`452`) this recipient.
    async fn rcpt(&self, recipient: &str) -> Result<RcptResponse, PolicyError>;
    /// End of DATA, before the spool: hold each recipient's place in its project's daily cap.
    async fn reserve(
        &self,
        req: &InboundReserveRequest,
    ) -> Result<InboundReserveResponse, PolicyError>;
    /// A reserved message was never spooled.
    /// `mailboxes`: those it was reserved for; none for app mail.
    async fn release(&self, in_id: &str, mailboxes: &[MailboxTarget]) -> Result<(), PolicyError>;
    /// A spooled message's recipients. `Final(409)`: the server refused it (a recipient's domain
    /// changed hands since RCPT); drop it.
    async fn accepted(&self, report: &AcceptedReport) -> Result<(), PolicyError>;
    /// Hand one recipient's copy over; the server signs it and POSTs it into the app.
    async fn deliver(
        &self,
        meta: &DeliverMeta,
        message: &[u8],
    ) -> Result<DeliverResponse, PolicyError>;
    /// The copy's retry window ran out.
    async fn failed(&self, report: &InboundFailedReport) -> Result<(), PolicyError>;
    /// The `mx.{domain}` certificate, or `None` while there isn't one.
    async fn mx_tls(&self) -> Result<Option<MxTlsResponse>, PolicyError>;
    /// A message reached `u-{token}@unsub.…` ([`PlatformRcpt::Unsubscribe`]): record it.
    async fn unsubscribe_mailto(&self, token: &str) -> Result<UnsubResponse, PolicyError>;
}

pub struct UdsInboundPolicy {
    short: UdsPolicyClient,
    long: UdsPolicyClient,
}

impl UdsInboundPolicy {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            short: UdsPolicyClient::new(path.clone()),
            long: UdsPolicyClient::new(path).with_timeout(DELIVER_TIMEOUT),
        }
    }
}

/// The deliver body: the metadata as one JSON line, `\n`, then the message as spooled.
pub fn deliver_body(meta: &DeliverMeta, message: &[u8]) -> Vec<u8> {
    let mut body = serde_json::to_vec(meta).expect("deliver meta serializes");
    body.push(b'\n');
    body.extend_from_slice(message);
    body
}

#[async_trait]
impl InboundPolicy for UdsInboundPolicy {
    async fn rcpt(&self, recipient: &str) -> Result<RcptResponse, PolicyError> {
        let req = RcptRequest {
            recipient: recipient.to_string(),
        };
        self.short.call(PATH_INBOUND_RCPT, &req).await
    }

    async fn reserve(
        &self,
        req: &InboundReserveRequest,
    ) -> Result<InboundReserveResponse, PolicyError> {
        self.short.call(PATH_INBOUND_RESERVE, req).await
    }

    async fn release(&self, in_id: &str, mailboxes: &[MailboxTarget]) -> Result<(), PolicyError> {
        let req = InboundReleaseRequest {
            in_id: in_id.to_string(),
            mailboxes: mailboxes.to_vec(),
        };
        self.short.report(PATH_INBOUND_RELEASE, &req).await
    }

    async fn accepted(&self, report: &AcceptedReport) -> Result<(), PolicyError> {
        self.short.report(PATH_INBOUND_ACCEPTED, report).await
    }

    async fn deliver(
        &self,
        meta: &DeliverMeta,
        message: &[u8],
    ) -> Result<DeliverResponse, PolicyError> {
        let (status, body) = self
            .long
            .post(PATH_INBOUND_DELIVER, deliver_body(meta, message))
            .await?;
        classify(status)?;
        serde_json::from_slice(&body)
            .map_err(|_| PolicyError::Retryable("deliver: unreadable answer".into()))
    }

    async fn failed(&self, report: &InboundFailedReport) -> Result<(), PolicyError> {
        self.short.report(PATH_INBOUND_FAILED, report).await
    }

    async fn mx_tls(&self) -> Result<Option<MxTlsResponse>, PolicyError> {
        let body = serde_json::to_vec(&MxTlsRequest {}).expect("serializes");
        let (status, body) = self.short.post(PATH_MX_TLS, body).await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        classify(status)?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|_| PolicyError::Retryable("mx-tls: unreadable answer".into()))
    }

    async fn unsubscribe_mailto(&self, token: &str) -> Result<UnsubResponse, PolicyError> {
        MarketingClient::unsubscribe_mailto(&self.short, token).await
    }
}
