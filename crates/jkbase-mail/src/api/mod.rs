//! The edge's HTTP surface (§4(a), §4(d), §4(e)), on loopback behind `jkbase-proxy` (which
//! terminates TLS for `mail.{domain}`):
//! - `POST /v1/send` — tenant sends ([`send`]);
//! - `POST /_provider/ses` — SNS-delivered SES events ([`provider`]);
//! - `GET /healthz`.
//!
//! Everything here is untrusted input. Nothing is logged from a message (no subject, body,
//! recipients) or from the `Authorization` header (P0-MAIL-10).

mod provider;
mod send;
mod serve;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use tokio::sync::{Notify, Semaphore};

use crate::policy::PolicyClient;
use crate::sns::SnsVerifier;
use crate::spool::Spool;

pub use serve::serve;

/// Largest `/v1/send` body. A 10 MiB message (D9) base64-encoded in `raw` is ~13.4 MiB, plus the
/// JSON around it.
pub const MAX_SEND_BODY: usize = 15 * 1024 * 1024;
/// The whole request body must arrive within this (slow-loris: a client trickling bytes holds a
/// connection and a buffer). 15 MiB in two minutes is ~128 KiB/s.
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// A token bucket. It meters only the SNS cert *fetch* (the one costly step a forged body can
/// trigger), never the route: a route-wide bucket let anyone flooding junk at `/_provider/ses` make
/// SNS's real bounce and complaint deliveries 429 until SNS gave up, so a tenant could dodge its own
/// reputation gate. Parsing, the topic match and a cached-cert signature check are cheap and
/// bounded by the connection cap and body limit.
pub struct TokenBucket {
    capacity: f64,
    per_sec: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(capacity: u32, per_sec: f64) -> Self {
        Self {
            capacity: f64::from(capacity),
            per_sec,
            tokens: f64::from(capacity),
            last: Instant::now(),
        }
    }

    /// Take one token at `now`; `false` = over the rate.
    pub fn take_at(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.per_sec).min(self.capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// `/v1/send` bodies being read or worked on at once. Each can hold ~4 copies of a 15 MiB body
/// (the read, the parsed `raw`, the decode, the canonical form), and the bearer is only checked for
/// shape until the server's gate runs, so without this 1024 fake-key connections could make the
/// edge allocate ~50 GiB. 16 × ~60 MiB stays under the unit's `MemoryMax`.
pub const SENDS_IN_FLIGHT: usize = 16;
/// How long a send waits for a slot before a 503 (the client retries).
pub const SEND_SLOT_WAIT: Duration = Duration::from_secs(30);

pub struct ApiState {
    pub policy: Arc<dyn PolicyClient>,
    pub spool: Arc<Spool>,
    /// `None`: provider events aren't configured, and `/_provider/ses` answers 404.
    pub sns: Option<Arc<SnsVerifier>>,
    /// GETs a verified `SubscribeURL`: HTTPS only, no redirects (the verifier pinned the host;
    /// a redirect would leave it).
    pub subscribe_client: reqwest::Client,
    /// See [`SENDS_IN_FLIGHT`]; taken before the body is read.
    pub send_slots: Arc<Semaphore>,
    /// Kicks the delivery worker after an accept.
    pub wake: Arc<Notify>,
}

impl ApiState {
    pub fn new(
        policy: Arc<dyn PolicyClient>,
        spool: Arc<Spool>,
        sns: Option<Arc<SnsVerifier>>,
        wake: Arc<Notify>,
    ) -> anyhow::Result<Self> {
        let subscribe_client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            policy,
            spool,
            sns,
            subscribe_client,
            send_slots: Arc::new(Semaphore::new(SENDS_IN_FLIGHT)),
            wake,
        })
    }
}

pub fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/v1/send", post(send::send))
        .route("/_provider/ses", post(provider::ses))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(state)
}

/// The tenant-facing error body: `{"error": message, "code": code}`.
pub(crate) fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        axum::Json(json!({ "error": message, "code": code })),
    )
        .into_response()
}

/// Read a request body: at most `max` bytes, all of it within `timeout`.
pub(crate) async fn read_body(
    body: axum::body::Body,
    max: usize,
    timeout: Duration,
) -> Result<bytes::Bytes, Response> {
    use http_body_util::{BodyExt, Limited};
    match tokio::time::timeout(timeout, Limited::new(body, max).collect()).await {
        Err(_) => Err(error(
            StatusCode::REQUEST_TIMEOUT,
            "timeout",
            "request body not received in time",
        )),
        Ok(Err(e)) if e.is::<http_body_util::LengthLimitError>() => Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "request body too large",
        )),
        Ok(Err(_)) => Err(error(
            StatusCode::BAD_REQUEST,
            "bad_body",
            "request body could not be read",
        )),
        Ok(Ok(c)) => Ok(c.to_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_refills_at_its_rate() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(2, 1.0);
        b.last = t0;
        assert!(b.take_at(t0));
        assert!(b.take_at(t0));
        assert!(!b.take_at(t0));
        assert!(!b.take_at(t0 + Duration::from_millis(500)));
        assert!(b.take_at(t0 + Duration::from_millis(1000)));
        // Refill never exceeds capacity.
        let later = t0 + Duration::from_secs(60);
        assert!(b.take_at(later) && b.take_at(later) && !b.take_at(later));
    }
}
