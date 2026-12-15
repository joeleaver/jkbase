//! The edge's HTTP surface (§4(a), §4(d), §4(e)), on loopback behind `jkbase-proxy` (which
//! terminates TLS for `mail.{domain}`):
//! - `POST /v1/send` — tenant sends ([`send`]);
//! - `POST /_provider/ses` — SNS-delivered SES events ([`provider`]);
//! - `GET /healthz`.
//!
//! Everything here is untrusted input. Nothing is logged from a message (no subject, body,
//! recipients) or from the `Authorization` header (P0-MAIL-10).
//!
//! **What an unauthenticated caller can cost.** A send's key is looked up before a single body
//! byte is read ([`keygate`]); an unknown key is a 401 with the body unread. So what's left to
//! anyone without a key, per source address, is small and bounded:
//! - [`SOURCE_REQUESTS`] requests in progress (each a loopback connection from the proxy, which
//!   holds the client's own slow headers on its timer and writes ours whole; [`serve`] closes a
//!   connection after one request and gives a head [`HEADER_READ_TIMEOUT`]);
//! - [`keygate::SOURCE_PENDING`] key lookups waiting or in flight, [`keygate::SOURCE_RATE`]/s
//!   after a burst, and platform-wide at most [`keygate::LOOKUPS_IN_FLIGHT`] at the server,
//!   handed out round-robin by source, so a flood from many addresses can't starve a tenant's.
//!
//! Bytes are only ever held for a known key, charged to its project ([`SEND_POOL`]: a per-project
//! cap within a total), and a body must keep up a minimum rate ([`body`]). The send pool (512 MiB
//! of bodies, 256 MiB of parse work), SNS bodies (64 MiB) and hyper's per-connection buffers
//! (1024 × 128 KiB) come to under 1 GiB, inside the unit's `MemoryMax=2G` with room for the worker.

pub mod admission;
mod body;
pub mod keygate;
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

pub use admission::{ClientId, Pool, PoolLimits};
pub use body::{BODY_GRACE, BODY_READ_TIMEOUT, MIN_BODY_RATE};
pub use keygate::{GATE_LIMITS, GateLimits, KeyCache, KeyGate};
pub use serve::{HEADER_READ_TIMEOUT, serve};

/// Largest `/v1/send` body. A 10 MiB message (D9) base64-encoded in `raw` is ~13.4 MiB, plus the
/// JSON around it.
pub const MAX_SEND_BODY: usize = 15 * 1024 * 1024;
/// Send bodies being read, charged per project. A project's share fits one largest body; no
/// project can hold more than a tenth of the pool.
pub const SEND_POOL: PoolLimits = PoolLimits {
    total_bytes: 512 << 20,
    client_bytes: 48 << 20,
    client_requests: 32,
    process_bytes: 256 << 20,
};
/// Sends in progress from one source address, key known or not.
pub const SOURCE_REQUESTS: usize = 32;
/// Counts requests per source address; holds no bytes.
pub const SOURCE_POOL: PoolLimits = PoolLimits {
    total_bytes: 0,
    client_bytes: 0,
    client_requests: SOURCE_REQUESTS,
    process_bytes: 0,
};
/// `/_provider/ses`, per client address. Its bodies are small and parsed in place.
pub const PROVIDER_POOL: PoolLimits = PoolLimits {
    total_bytes: 64 << 20,
    client_bytes: 8 << 20,
    client_requests: 32,
    process_bytes: 0,
};
// Every pool's per-client share must fit one largest body, or that body could never arrive.
const _: () = assert!(SEND_POOL.client_bytes >= MAX_SEND_BODY);
const _: () = assert!(PROVIDER_POOL.client_bytes >= crate::sns::MAX_BODY_BYTES);

pub struct ApiState {
    pub policy: Arc<dyn PolicyClient>,
    pub spool: Arc<Spool>,
    /// `None`: provider events aren't configured, and `/_provider/ses` answers 404.
    pub sns: Option<Arc<SnsVerifier>>,
    /// GETs a verified `SubscribeURL`: HTTPS only, no redirects (the verifier pinned the host;
    /// a redirect would leave it).
    pub subscribe_client: reqwest::Client,
    /// Send bodies, per project ([`SEND_POOL`]).
    pub sends: Arc<Pool>,
    /// Sends in progress, per source address ([`SOURCE_POOL`]).
    pub sources: Arc<Pool>,
    pub provider: Arc<Pool>,
    /// Key lookups before a body is read ([`keygate`]).
    pub keys: Arc<KeyGate>,
    pub known_keys: KeyCache,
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
            sends: Pool::new(SEND_POOL),
            sources: Pool::new(SOURCE_POOL),
            provider: Pool::new(PROVIDER_POOL),
            keys: KeyGate::new(GATE_LIMITS),
            known_keys: KeyCache::default(),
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
