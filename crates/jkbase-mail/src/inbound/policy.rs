//! The inbound half of the edge protocol (`jkbase_common::mail_inbound`): the edge asks, the
//! server decides. Same socket and status semantics as [`crate::policy`] (2xx done, 4xx final,
//! anything else retry), on the same client.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use hyper::StatusCode;
use jkbase_common::mail_inbound::*;

use jkbase_common::mail_letter_ids::{LetterIdsRequest, LetterIdsResponse, PATH_LETTER_IDS};
use jkbase_common::mail_marketing::UnsubResponse;

use super::mailbox::upload::Spooled;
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
    /// The same for a mailbox's copy, whose message is read from the spool as it is sent. An error
    /// may be the file's: [`Trouble`](super::mailbox::upload::Trouble) knows.
    async fn deliver_spooled(
        &self,
        meta: &DeliverMeta,
        message: Spooled,
    ) -> Result<DeliverResponse, PolicyError> {
        let _ = (meta, message);
        Err(PolicyError::Retryable("mailboxes not supported".into()))
    }
    /// The writers' ids of the letters that a mailbox's mail names by the provider's.
    async fn letter_ids(
        &self,
        _req: &LetterIdsRequest,
    ) -> Result<BTreeMap<String, String>, PolicyError> {
        Err(PolicyError::Retryable("no answer".into()))
    }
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

/// The metadata as one JSON line, `\n`.
fn deliver_head(meta: &DeliverMeta) -> Vec<u8> {
    let mut head = serde_json::to_vec(meta).expect("deliver meta serializes");
    head.push(b'\n');
    head
}

/// The deliver body: [`deliver_head`], then the message as spooled.
pub fn deliver_body(meta: &DeliverMeta, message: &[u8]) -> Vec<u8> {
    let mut body = deliver_head(meta);
    body.extend_from_slice(message);
    body
}

fn deliver_answer(
    (status, body): (StatusCode, bytes::Bytes),
) -> Result<DeliverResponse, PolicyError> {
    classify(status)?;
    serde_json::from_slice(&body)
        .map_err(|_| PolicyError::Retryable("deliver: unreadable answer".into()))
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
        let body = deliver_body(meta, message);
        deliver_answer(self.long.post(PATH_INBOUND_DELIVER, body).await?)
    }

    async fn deliver_spooled(
        &self,
        meta: &DeliverMeta,
        message: Spooled,
    ) -> Result<DeliverResponse, PolicyError> {
        let body = message.upload(deliver_head(meta));
        deliver_answer(self.long.post_body(PATH_INBOUND_DELIVER, body).await?)
    }

    async fn letter_ids(
        &self,
        req: &LetterIdsRequest,
    ) -> Result<BTreeMap<String, String>, PolicyError> {
        let r: LetterIdsResponse = self.short.call(PATH_LETTER_IDS, req).await?;
        Ok(r.ids)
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    fn meta() -> DeliverMeta {
        DeliverMeta {
            in_id: "in_01".into(),
            project_id: "p".into(),
            recipient: "a@b.test".into(),
            envelope_from: String::new(),
            auth_results: "mx; none".into(),
            remote_ip: "192.0.2.1".into(),
            body_sha256: "00".into(),
            mailbox: None,
            body_lost: false,
        }
    }

    /// An app's copy on the wire, as every server so far has had it.
    #[tokio::test]
    async fn an_apps_copy_is_the_same_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s");
        let l = UnixListener::bind(&sock).unwrap();
        let want = concat!(
            "POST /v1/inbound/deliver HTTP/1.1\r\n",
            "host: jkbase-server\r\n",
            "content-type: application/json\r\n",
            "content-length: 167\r\n",
            "\r\n",
            r#"{"in_id":"in_01","project_id":"p","recipient":"a@b.test","envelope_from":"","#,
            r#""auth_results":"mx; none","remote_ip":"192.0.2.1","body_sha256":"00"}"#,
            "\nSubject: s\r\n\r\nhello\r\n",
        );
        let server = tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut got = vec![0; want.len()];
            c.read_exact(&mut got).await.unwrap();
            let answer = r#"{"outcome":"delivered"}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n",
                answer.len()
            );
            c.write_all(format!("{head}{answer}").as_bytes())
                .await
                .unwrap();
            let mut more = Vec::new();
            c.read_to_end(&mut more).await.unwrap();
            assert!(more.is_empty());
            String::from_utf8(got).unwrap()
        });
        let p = UdsInboundPolicy::new(&sock);
        let said = p.deliver(&meta(), b"Subject: s\r\n\r\nhello\r\n").await;
        assert_eq!(said.unwrap(), DeliverResponse::Delivered);
        assert_eq!(server.await.unwrap(), want);
    }
}
