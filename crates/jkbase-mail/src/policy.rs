//! The policy client: this process's only window onto policy (§3, D4). Every decision — whether a
//! send may go, which provider tenant it uses, what an event means — is `jkbase-server`'s, asked
//! over HTTP/1.1 + JSON on its local Unix socket (`jkbase_common::mail_edge`).
//!
//! What the edge does with an answer depends on one distinction, so it is typed: a **final** answer
//! (409 "this report can never apply", 400 "malformed", 413 "too large") is never retried, while a
//! **retryable** one (a 5xx, any other 4xx, an IO error, a timeout, an unreadable body) keeps the
//! envelope spooled and tries again later. Getting that backwards either loses mail
//! or retries forever.

use std::collections::BTreeMap;
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::StatusCode;
use hyper::body::Body;
use hyper_util::rt::TokioIo;
#[cfg(doc)]
use jkbase_common::mail_attest::{ATTEST_GATEWAY, ATTEST_TICKET};
use jkbase_common::mail_attest::{AttestResponse, attest_socket_path};
use jkbase_common::mail_edge::*;
use jkbase_common::mail_letter_ids::{LetterIdsRequest, LetterIdsResponse, PATH_LETTER_IDS};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::task::JoinSet;

/// Whole-request deadline (connect, send, read). The server answers from one store transaction; a
/// call that takes longer than this is a stuck server, and the caller retries.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest response the server sends (an authorization or a verdict); past this it isn't one.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    /// 400, 409 or 413: this request will never succeed as sent. Don't retry it.
    #[error("policy server refused the request: HTTP {0}")]
    Final(u16),
    /// A 5xx, an IO error or a timeout: try again later.
    #[error("policy server unavailable: {0}")]
    Retryable(String),
}

impl PolicyError {
    pub fn is_final(&self) -> bool {
        matches!(self, PolicyError::Final(_))
    }
}

/// The refusals that are about the request itself: 400 malformed, 409 "can never apply", 413 too
/// large. Only these are final. Any other 4xx is no verdict on the message: 404/405 (a path or
/// method the server doesn't have) and 415/422 (a body shape it doesn't read) are what an
/// edge/server version skew mid-upgrade answers, which the upgraded server then takes; the rest
/// (401, 429, …) the protocol never sends, so they say nothing final either.
const FINAL_STATUSES: [u16; 3] = [400, 409, 413];

/// Map a response status onto the protocol's semantics (`jkbase_control::mail::edge`): 2xx done,
/// [`FINAL_STATUSES`] final, anything else (5xx, any other 4xx, a status the protocol never
/// sends) retryable — when in doubt, keep the mail.
pub fn classify(status: StatusCode) -> Result<(), PolicyError> {
    if status.is_success() {
        Ok(())
    } else if FINAL_STATUSES.contains(&status.as_u16()) {
        Err(PolicyError::Final(status.as_u16()))
    } else {
        Err(PolicyError::Retryable(format!("HTTP {}", status.as_u16())))
    }
}

#[async_trait]
pub trait PolicyClient: Send + Sync {
    /// Whose is this key? Asked before a send's body is read; only `authorize` is the gate.
    async fn key(&self, key_secret: &str) -> Result<KeyResponse, PolicyError>;
    /// Who is connected on this accepted submission socket (M3)? The socket itself goes to the
    /// server, which reads the peer from it (`jkbase_common::mail_attest`): asked before the
    /// banner ([`ATTEST_GATEWAY`]) and for each message's `authorize` ticket ([`ATTEST_TICKET`]).
    /// A client that can't say refuses everyone.
    async fn attest(&self, _op: u8, _sock: BorrowedFd<'_>) -> Result<AttestResponse, PolicyError> {
        Ok(AttestResponse::Unknown)
    }
    /// The policy gate and reservation (§4(d)). A refusal is an `Ok`: it's an answer, not a fault.
    async fn authorize(&self, req: &AuthorizeRequest) -> Result<AuthorizeResponse, PolicyError>;
    /// May a letter go to `recipient`, by itself? A client that can't say keeps it waiting.
    async fn letter_recipient(
        &self,
        _gateway_ticket: &str,
        _recipient: &str,
    ) -> Result<LetterRecipientResponse, PolicyError> {
        Err(PolicyError::Retryable("no answer".into()))
    }
    /// Give back a reservation the edge couldn't spool.
    async fn release(&self, send_id: &str) -> Result<(), PolicyError>;
    /// May this spooled send's next copy go now, and to whom?
    async fn check(&self, send_id: &str) -> Result<CheckResponse, PolicyError>;
    /// The provider refused this send's copy: `Proceed` = for good.
    async fn check_refused(&self, send_id: &str) -> Result<CheckResponse, PolicyError> {
        self.check(send_id).await
    }
    /// The provider accepted `recipient`'s copy under this id.
    async fn submitted(
        &self,
        send_id: &str,
        recipient: &str,
        provider_message_id: &str,
    ) -> Result<(), PolicyError>;
    /// The provider accepted a letter, for all of `recipients` at once, under this id.
    /// `message_id`: what its writer called it.
    async fn submitted_letter(
        &self,
        send_id: &str,
        recipients: &[String],
        provider_message_id: &str,
        message_id: Option<&str>,
    ) -> Result<(), PolicyError>;
    /// The provider's ids of the letters that one on its way out names by its writer's.
    async fn letter_ids(
        &self,
        _req: &LetterIdsRequest,
    ) -> Result<BTreeMap<String, String>, PolicyError> {
        Err(PolicyError::Retryable("no answer".into()))
    }
    /// `recipient`'s copy will never go; `None` for every copy still to be sent.
    async fn failed(
        &self,
        send_id: &str,
        recipient: Option<&str>,
        reason: &str,
    ) -> Result<(), PolicyError>;
    /// One authenticated provider event.
    async fn event(&self, ev: &ProviderEvent) -> Result<EventOutcome, PolicyError>;
    /// Whether the server answers and its store takes a write: how the event poller tells an
    /// outage of ours from some projects' events failing.
    async fn health(&self) -> Result<(), PolicyError>;
}

/// [`PolicyClient`] over the server's Unix socket. One connection per call: calls are a handful a
/// second at most, and a fresh connection can't be left half-read by an earlier timeout.
pub struct UdsPolicyClient {
    path: PathBuf,
    /// The attestation socket beside it ([`attest_socket_path`]).
    attest_path: PathBuf,
    timeout: Duration,
}

impl UdsPolicyClient {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            attest_path: attest_socket_path(&path),
            path,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// POST `body` as JSON to `path`; `Ok((status, body))` for any status the server answered.
    pub(crate) async fn post(
        &self,
        path: &str,
        body: Vec<u8>,
    ) -> Result<(StatusCode, Bytes), PolicyError> {
        self.post_body(path, Full::new(Bytes::from(body))).await
    }

    /// As [`Self::post`], with a body that may be read as it is sent: only as fast as the server
    /// takes it, and all within the one time limit.
    pub(crate) async fn post_body<B>(
        &self,
        path: &str,
        body: B,
    ) -> Result<(StatusCode, Bytes), PolicyError>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        match tokio::time::timeout(self.timeout, self.post_inner(path, body)).await {
            Ok(r) => r,
            Err(_) => Err(PolicyError::Retryable("timed out".into())),
        }
    }

    async fn post_inner<B>(&self, path: &str, body: B) -> Result<(StatusCode, Bytes), PolicyError>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let io_err =
            |what: &str, e: &dyn std::fmt::Display| PolicyError::Retryable(format!("{what}: {e}"));
        let stream = tokio::net::UnixStream::connect(&self.path)
            .await
            .map_err(|e| io_err("connect", &e))?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| io_err("handshake", &e))?;
        // The connection ends with the response, or with this future, on timeout.
        let mut task = JoinSet::new();
        task.spawn(conn);
        let req = hyper::Request::post(path)
            .header(hyper::header::HOST, "jkbase-server")
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(body)
            .map_err(|e| io_err("request", &e))?;
        let res = sender.send_request(req).await;
        let out = async {
            let resp = res.map_err(|e| io_err("send", &e))?;
            let status = resp.status();
            let body = Limited::new(resp.into_body(), MAX_RESPONSE_BYTES)
                .collect()
                .await
                .map_err(|e| io_err("read", &*e))?
                .to_bytes();
            Ok((status, body))
        }
        .await;
        drop(task);
        out
    }

    /// A call whose 200 carries a JSON answer.
    pub(crate) async fn call<Req: Serialize + Sync, Resp: DeserializeOwned>(
        &self,
        path: &str,
        req: &Req,
    ) -> Result<Resp, PolicyError> {
        let body = serde_json::to_vec(req).map_err(|e| PolicyError::Retryable(e.to_string()))?;
        let (status, body) = self.post(path, body).await?;
        classify(status)?;
        // A 2xx we can't read is a server/edge version skew: keep the mail and retry.
        serde_json::from_slice(&body)
            .map_err(|_| PolicyError::Retryable(format!("{path}: unreadable answer")))
    }

    /// A report whose answer is the status alone.
    pub(crate) async fn report<Req: Serialize + Sync>(
        &self,
        path: &str,
        req: &Req,
    ) -> Result<(), PolicyError> {
        let body = serde_json::to_vec(req).map_err(|e| PolicyError::Retryable(e.to_string()))?;
        let (status, _) = self.post(path, body).await?;
        classify(status)
    }
}

#[async_trait]
impl PolicyClient for UdsPolicyClient {
    async fn key(&self, key_secret: &str) -> Result<KeyResponse, PolicyError> {
        let req = KeyRequest {
            key_secret: key_secret.into(),
        };
        self.call(PATH_KEY, &req).await
    }

    async fn attest(&self, op: u8, sock: BorrowedFd<'_>) -> Result<AttestResponse, PolicyError> {
        crate::attest::attest(&self.attest_path, op, sock, self.timeout).await
    }

    async fn authorize(&self, req: &AuthorizeRequest) -> Result<AuthorizeResponse, PolicyError> {
        self.call(PATH_AUTHORIZE, req).await
    }

    async fn letter_recipient(
        &self,
        gateway_ticket: &str,
        recipient: &str,
    ) -> Result<LetterRecipientResponse, PolicyError> {
        let req = LetterRecipientRequest {
            gateway_ticket: gateway_ticket.into(),
            recipient: recipient.into(),
        };
        self.call(PATH_LETTER_RECIPIENT, &req).await
    }

    async fn release(&self, send_id: &str) -> Result<(), PolicyError> {
        let req = ReleaseRequest {
            send_id: send_id.into(),
        };
        self.report(PATH_RELEASE, &req).await
    }

    async fn check(&self, send_id: &str) -> Result<CheckResponse, PolicyError> {
        let req = CheckRequest {
            send_id: send_id.into(),
            refused: false,
        };
        self.call(PATH_CHECK, &req).await
    }

    async fn check_refused(&self, send_id: &str) -> Result<CheckResponse, PolicyError> {
        let req = CheckRequest {
            send_id: send_id.into(),
            refused: true,
        };
        self.call(PATH_CHECK, &req).await
    }

    async fn submitted(
        &self,
        send_id: &str,
        recipient: &str,
        provider_message_id: &str,
    ) -> Result<(), PolicyError> {
        let req = SubmittedReport {
            send_id: send_id.into(),
            recipient: recipient.into(),
            provider_message_id: provider_message_id.into(),
            recipients: Vec::new(),
            message_id: None,
        };
        self.report(PATH_SUBMITTED, &req).await
    }

    async fn submitted_letter(
        &self,
        send_id: &str,
        recipients: &[String],
        provider_message_id: &str,
        message_id: Option<&str>,
    ) -> Result<(), PolicyError> {
        let req = SubmittedReport {
            send_id: send_id.into(),
            recipient: recipients.first().cloned().unwrap_or_default(),
            provider_message_id: provider_message_id.into(),
            recipients: recipients.to_vec(),
            message_id: message_id.map(Into::into),
        };
        self.report(PATH_SUBMITTED, &req).await
    }

    async fn letter_ids(
        &self,
        req: &LetterIdsRequest,
    ) -> Result<BTreeMap<String, String>, PolicyError> {
        let r: LetterIdsResponse = self.call(PATH_LETTER_IDS, req).await?;
        Ok(r.ids)
    }

    async fn failed(
        &self,
        send_id: &str,
        recipient: Option<&str>,
        reason: &str,
    ) -> Result<(), PolicyError> {
        let req = FailedReport {
            send_id: send_id.into(),
            recipient: recipient.map(Into::into),
            reason: reason.into(),
        };
        self.report(PATH_FAILED, &req).await
    }

    async fn event(&self, ev: &ProviderEvent) -> Result<EventOutcome, PolicyError> {
        let r: EventResponse = self.call(PATH_EVENT, ev).await?;
        Ok(r.outcome)
    }

    async fn health(&self) -> Result<(), PolicyError> {
        self.report(PATH_HEALTH, &HealthRequest {}).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::StatusCode as S;
    use axum::routing::post;

    #[test]
    fn status_mapping() {
        assert!(classify(S::OK).is_ok());
        assert!(classify(S::NO_CONTENT).is_ok());
        assert!(matches!(
            classify(S::CONFLICT),
            Err(PolicyError::Final(409))
        ));
        assert!(matches!(
            classify(S::BAD_REQUEST),
            Err(PolicyError::Final(400))
        ));
        assert!(matches!(
            classify(S::PAYLOAD_TOO_LARGE),
            Err(PolicyError::Final(413))
        ));
        for s in [
            // Version skew (a path, method or body shape the server doesn't have yet).
            S::NOT_FOUND,
            S::METHOD_NOT_ALLOWED,
            S::UNSUPPORTED_MEDIA_TYPE,
            S::UNPROCESSABLE_ENTITY,
            S::INTERNAL_SERVER_ERROR,
            S::SERVICE_UNAVAILABLE,
            S::BAD_GATEWAY,
        ] {
            assert!(matches!(classify(s), Err(PolicyError::Retryable(_))), "{s}");
        }
        // A status the protocol never sends keeps the mail rather than dropping it.
        assert!(matches!(
            classify(S::MOVED_PERMANENTLY),
            Err(PolicyError::Retryable(_))
        ));
    }

    /// A fake server on a real socket: each path answers a fixed status.
    async fn serve(dir: &std::path::Path) -> PathBuf {
        let sock = dir.join("policy.sock");
        let app = Router::new()
            .route(PATH_RELEASE, post(|| async { S::CONFLICT }))
            .route(PATH_FAILED, post(|| async { S::SERVICE_UNAVAILABLE }))
            .route(PATH_SUBMITTED, post(|| async { S::OK }))
            .route(PATH_CHECK, post(|| async { (S::OK, "not json") }))
            .route(
                PATH_KEY,
                post(|axum::Json(r): axum::Json<KeyRequest>| async move {
                    axum::Json(match r.key_secret.as_str() {
                        "jkmk_known" => KeyResponse::Known {
                            tenant_id: "t1".into(),
                            project_id: "p1".into(),
                        },
                        _ => KeyResponse::Unknown,
                    })
                }),
            )
            .route(
                PATH_EVENT,
                post(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    S::OK
                }),
            )
            .route(
                PATH_AUTHORIZE,
                post(|axum::Json(r): axum::Json<AuthorizeRequest>| async move {
                    assert_eq!(r.from, "a@b.example");
                    axum::Json(AuthorizeResponse::Refused(Refusal {
                        code: RefusalCode::Paused,
                        message: "paused".into(),
                    }))
                }),
            );
        let l = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        sock
    }

    #[tokio::test]
    async fn client_maps_server_answers() {
        let dir = tempfile::tempdir().unwrap();
        let sock = serve(dir.path()).await;
        let c = UdsPolicyClient::new(&sock).with_timeout(Duration::from_millis(500));
        assert!(matches!(c.release("s").await, Err(PolicyError::Final(409))));
        assert!(matches!(
            c.failed("s", None, "x").await,
            Err(PolicyError::Retryable(_))
        ));
        assert!(c.submitted("s", "r@x.example", "p").await.is_ok());
        assert_eq!(
            c.key("jkmk_known").await.unwrap(),
            KeyResponse::Known {
                tenant_id: "t1".into(),
                project_id: "p1".into()
            }
        );
        assert_eq!(c.key("jkmk_other").await.unwrap(), KeyResponse::Unknown);
        // A 200 we can't parse is skew, not a verdict.
        assert!(matches!(c.check("s").await, Err(PolicyError::Retryable(_))));
        let ev = ProviderEvent {
            notification_id: "n".into(),
            provider_message_id: "p".into(),
            kind: ProviderEventKind::Reject,
            timestamp: 1,
            said: Default::default(),
        };
        assert!(matches!(c.event(&ev).await, Err(PolicyError::Retryable(_))));
        let r = c
            .authorize(&AuthorizeRequest {
                key_secret: Some("k".into()),
                gateway_ticket: None,
                stream: Stream::Transactional,
                from: "a@b.example".into(),
                sender: None,
                recipients: vec!["c@d.example".into()],
                size: 1,
                list: None,
                body_hash: None,
                mail_from: None,
            })
            .await
            .unwrap();
        assert!(matches!(r, AuthorizeResponse::Refused(f) if f.code == RefusalCode::Paused));
    }

    #[tokio::test]
    async fn no_server_is_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let c = UdsPolicyClient::new(dir.path().join("absent.sock"));
        assert!(matches!(
            c.release("s").await,
            Err(PolicyError::Retryable(_))
        ));
    }
}
