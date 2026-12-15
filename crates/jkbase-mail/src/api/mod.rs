//! The edge's HTTP surface (§4(a), §4(d), §4(e)), on loopback behind `jkbase-proxy` (which
//! terminates TLS for `mail.{domain}`):
//! - `POST /v1/send` — tenant sends ([`send`]);
//! - `POST /_provider/ses` — SNS-delivered SES events ([`provider`]);
//! - `GET /healthz`.
//!
//! Everything here is untrusted input. Nothing is logged from a message (no subject, body,
//! recipients) or from the `Authorization` header (P0-MAIL-10).
//!
//! What unauthenticated and slow clients can cost is bounded in [`admission`] and [`body`]. The
//! pools below hold at most 320 + 320 MiB of bodies being read, 192 + 192 MiB of parse work and
//! 64 MiB of SNS bodies; hyper's per-connection buffers add at most 1024 × 128 KiB
//! ([`serve`]). That's ~1.2 GiB, under the unit's `MemoryMax=2G` with room for the worker.

pub mod admission;
mod body;
mod provider;
mod send;
mod serve;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use tokio::sync::Notify;

use crate::policy::PolicyClient;
use crate::sns::SnsVerifier;
use crate::spool::Spool;

pub use admission::{ClientId, KnownKeys, Pool, PoolLimits};
pub use body::{BODY_GRACE, BODY_READ_TIMEOUT, MIN_BODY_RATE};
pub use serve::serve;

/// Largest `/v1/send` body. A 10 MiB message (D9) base64-encoded in `raw` is ~13.4 MiB, plus the
/// JSON around it.
pub const MAX_SEND_BODY: usize = 15 * 1024 * 1024;
/// The send pool for keys the server hasn't authorized yet (unknown, fake, or not seen since a
/// restart), charged per client address. One client's share fits one largest body.
pub const ANON_SEND_POOL: PoolLimits = PoolLimits {
    total_bytes: 320 << 20,
    client_bytes: 16 << 20,
    client_requests: 32,
    process_bytes: 192 << 20,
};
/// The send pool for keys the server has authorized ([`KnownKeys`]), charged per project.
pub const TENANT_SEND_POOL: PoolLimits = PoolLimits {
    total_bytes: 320 << 20,
    client_bytes: 48 << 20,
    client_requests: 64,
    process_bytes: 192 << 20,
};
/// `/_provider/ses`, per client address. Its bodies are small and parsed in place.
pub const PROVIDER_POOL: PoolLimits = PoolLimits {
    total_bytes: 64 << 20,
    client_bytes: 8 << 20,
    client_requests: 32,
    process_bytes: 0,
};
// Every pool's per-client share must fit one largest body, or that body could never arrive.
const _: () = assert!(ANON_SEND_POOL.client_bytes >= MAX_SEND_BODY);
const _: () = assert!(TENANT_SEND_POOL.client_bytes >= MAX_SEND_BODY);
const _: () = assert!(PROVIDER_POOL.client_bytes >= crate::sns::MAX_BODY_BYTES);

pub struct ApiState {
    pub policy: Arc<dyn PolicyClient>,
    pub spool: Arc<Spool>,
    /// `None`: provider events aren't configured, and `/_provider/ses` answers 404.
    pub sns: Option<Arc<SnsVerifier>>,
    /// GETs a verified `SubscribeURL`: HTTPS only, no redirects (the verifier pinned the host;
    /// a redirect would leave it).
    pub subscribe_client: reqwest::Client,
    /// Sends with a key the server hasn't vouched for ([`ANON_SEND_POOL`]).
    pub anon_sends: Arc<Pool>,
    /// Sends with a key it has ([`TENANT_SEND_POOL`]).
    pub tenant_sends: Arc<Pool>,
    pub provider: Arc<Pool>,
    pub known_keys: KnownKeys,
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
            anon_sends: Pool::new(ANON_SEND_POOL),
            tenant_sends: Pool::new(TENANT_SEND_POOL),
            provider: Pool::new(PROVIDER_POOL),
            known_keys: KnownKeys::default(),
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
