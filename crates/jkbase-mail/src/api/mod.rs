//! The edge's HTTP surface (§4(a), §4(d), §4(e)), on loopback behind `jkbase-proxy` (which
//! terminates TLS for `mail.{domain}`):
//! - `POST /v1/send` — tenant sends ([`send`]);
//! - `GET /healthz`;
//! - `GET /capabilities`, for the server on this machine only (docs/start-check.md).
//!
//! SES events don't come in here: the edge pulls them from its own queue ([`crate::events`]).
//!
//! Everything here is untrusted input. Nothing is logged from a message (no subject, body,
//! recipients) or from the `Authorization` header (P0-MAIL-10).
//!
//! **What a caller can cost.** A send's key is looked up before a single body byte is read
//! ([`keygate`]), and the server answers `Known` only for a key whose project can send now
//! (approved by an admin, D11; not paused; not bandwidth-blocked). Anything else is a 401 with
//! the body unread. So minting keys, or projects, buys nothing: until an admin approves a project
//! its keys cost the edge exactly what a made-up key does.
//!
//! - **Before the key is known** (anyone): per source address (IPv6 by /64) [`SOURCE_REQUESTS`]
//!   requests in progress, of which [`keygate::SOURCE_PENDING`] may wait for a lookup (each at
//!   most [`keygate::LOOKUP_WAIT`]) and [`keygate::SOURCE_RATE`]/s after a burst; a cached key
//!   passes at once. Platform-wide at most [`keygate::LOOKUPS_IN_FLIGHT`] lookups at the server,
//!   handed out round-robin by source. Such a connection holds no body (hyper reads none until
//!   the handler asks) and at most [`CONN_BUF_BYTES`] of buffer.
//! - **After** (a sending tenant): every request and byte is charged to the **tenant**, however
//!   many projects or keys it holds: [`TENANT_REQUESTS`] requests and [`TENANT_BYTES`] of body at
//!   once, out of [`SEND_POOL`]'s [`SEND_REQUESTS`] and [`SEND_BYTES`]. A body must keep up a
//!   minimum rate ([`body`]), so a stalled one holds its bytes at most [`BODY_READ_TIMEOUT`] and
//!   an empty one [`BODY_GRACE`], and either only inside its tenant's share. Parse work, once a
//!   body is whole, is the tenant's too: [`TENANT_PROCESS_BYTES`] of [`PROCESS_BYTES`], so its
//!   queue of maximal, deeply nested bodies is parsed one at a time and never delays another's.
//!
//! **The arithmetic.** Bytes: a tenant at its cap holds 32 MiB (two largest bodies) of 512 MiB,
//! so filling the pool takes 16 approved tenants acting together; 4 at their cap leave 384 MiB
//! (25 largest bodies) for everyone else. Parse work: a tenant holds at most 48 MiB of 256 MiB,
//! so delaying everyone's parse takes 5 approved tenants acting together. Connections
//! ([`MAX_CONNECTIONS`], 4096, shared with the recipient pages): sending tenants together hold at
//! most 1024 (64 tenants at their 16), and the pages' form reads, the only page connections held
//! at the client's pace, 2048 (1024 per page family, 16 per source, 2 s each, counted before the
//! read); the 1024 left are for pre-key requests (at most 2 waiting per source for at most 5 s
//! each) and pages waiting on the server. Holding those takes some 512 addresses (or IPv6 /64s;
//! a known limit) sending without pause. Memory: bodies 512 MiB + parse work 256 MiB + hyper
//! buffers 4096 × 32 KiB = 128 MiB, plus what the kernel buffers for connections that aren't
//! being read (a loopback socket's receive buffer stays at `tcp_rmem`'s default, 128 KiB, unless
//! it is read: 4096 × 128 KiB = 512 MiB at worst), plus the SES event poller's hand
//! (`events::HELD_MAX` + a batch, 1010 SNS envelopes of at most 256 KiB: ~253 MiB): under
//! 1.75 GiB, inside the unit's `MemoryMax=3G`, which also covers the SMTP sessions' own
//! `--smtp-memory-mib`.

pub mod admission;
mod body;
pub mod keygate;
mod send;
mod serve;

use jkbase_common::mail_edge::MAX_PERSONAL_MESSAGE_BYTES;
use jkbase_common::needs::{EDGE_CAPABILITIES, PATH_CAPABILITIES, capabilities_text};
use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use tokio::sync::Notify;

use crate::policy::PolicyClient;
use crate::spool::Spool;

pub use admission::{ClientId, Pool, PoolLimits};
pub use body::{BODY_GRACE, BODY_READ_TIMEOUT, MIN_BODY_RATE};
pub use keygate::{GATE_LIMITS, GateLimits, KeyCache, KeyGate};
pub(crate) use send::is_mail_key;
pub use serve::{
    CONN_BUF_BYTES, FD_HEADROOM, HEADER_READ_TIMEOUT, MAX_CONNECTIONS, MIN_OPEN_FILES,
    check_open_files, check_open_files_for, serve,
};

/// Largest `/v1/send` body. A 10 MiB message (D9) base64-encoded in `raw` is ~13.4 MiB, plus the
/// JSON around it.
pub const MAX_SEND_BODY: usize = 15 * 1024 * 1024;
/// Send bodies in memory at once, from every tenant together.
pub const SEND_BYTES: usize = 512 << 20;
/// Sends past the key check at once, from every tenant together: a quarter of
/// [`MAX_CONNECTIONS`], so sending tenants can never hold the slots a new request needs.
pub const SEND_REQUESTS: usize = MAX_CONNECTIONS / 4;
/// One tenant's share, whatever its number of projects and keys: two largest bodies, and
/// [`SEND_BYTES`] / [`TENANT_BYTES`] = 16 tenants at their cap to fill the pool.
pub const TENANT_BYTES: usize = 32 << 20;
/// Sends in progress for one tenant: [`SEND_REQUESTS`] / [`TENANT_REQUESTS`] = 64 tenants to fill.
pub const TENANT_REQUESTS: usize = 16;
/// Parse work (~[`admission::PROCESS_COPIES`] more copies of a whole body) at once, from every
/// tenant together.
pub const PROCESS_BYTES: usize = 256 << 20;
/// One tenant's share of [`PROCESS_BYTES`]: one largest body's parse, so a tenant's queue of
/// maximal, deeply nested bodies is parsed one at a time and waits on its own share.
pub const TENANT_PROCESS_BYTES: usize = 48 << 20;
/// Send bodies being read, charged per tenant ([`ClientId::Tenant`]).
pub const SEND_POOL: PoolLimits = PoolLimits {
    total_bytes: SEND_BYTES,
    total_requests: SEND_REQUESTS,
    client_bytes: TENANT_BYTES,
    client_requests: TENANT_REQUESTS,
    process_bytes: PROCESS_BYTES,
    client_process_bytes: TENANT_PROCESS_BYTES,
};
/// One project's share of [`LETTER_POOL`]: one largest letter, held twice as it is read.
pub const LETTER_BYTES: usize = 2 * MAX_PERSONAL_MESSAGE_BYTES as usize;
/// Letters from mail VMs being read ([`ClientId::Mailboxes`]): a pool of their own, so that people
/// attaching photos never take the room of the apps' mail. Per project, unlike the apps' pools: a
/// mail VM takes the operator's approval and part of the host's mail memory, so they aren't cheap to
/// make. It takes eight at their cap to fill it.
pub const LETTER_POOL: PoolLimits = PoolLimits {
    total_bytes: 8 * LETTER_BYTES,
    total_requests: 128,
    client_bytes: LETTER_BYTES,
    client_requests: 4,
    process_bytes: 2 * admission::PROCESS_COPIES * MAX_PERSONAL_MESSAGE_BYTES as usize,
    client_process_bytes: admission::PROCESS_COPIES * MAX_PERSONAL_MESSAGE_BYTES as usize,
};
/// Sends in progress from one source address, key known or not.
pub const SOURCE_REQUESTS: usize = 32;
/// Counts requests per source address; holds no bytes.
pub const SOURCE_POOL: PoolLimits = PoolLimits {
    total_bytes: 0,
    total_requests: usize::MAX,
    client_bytes: 0,
    client_requests: SOURCE_REQUESTS,
    process_bytes: 0,
    client_process_bytes: 0,
};
// A tenant's share must fit two largest bodies (one could never arrive otherwise; two lets a
// tenant send while another of its bodies is still arriving).
const _: () = assert!(TENANT_BYTES >= 2 * MAX_SEND_BODY);
// Several tenants at their cap must leave the pool usable: at least 16 to fill either budget.
const _: () = assert!(SEND_BYTES / TENANT_BYTES >= 16 && SEND_REQUESTS / TENANT_REQUESTS >= 16);
// A tenant's parse share fits one largest body's parse, and filling the budget takes 5 tenants.
const _: () = assert!(TENANT_PROCESS_BYTES >= admission::PROCESS_COPIES * MAX_SEND_BODY);
const _: () = assert!(PROCESS_BYTES / TENANT_PROCESS_BYTES >= 5);
// Sending tenants together leave most connections to requests whose key isn't known yet.
const _: () = assert!(SEND_REQUESTS * 4 <= MAX_CONNECTIONS);

pub struct ApiState {
    pub policy: Arc<dyn PolicyClient>,
    pub spool: Arc<Spool>,
    /// Sends and their bodies, per tenant ([`SEND_POOL`]).
    pub sends: Arc<Pool>,
    /// Letters and their bodies, per project ([`LETTER_POOL`]).
    pub letters: Arc<Pool>,
    /// Sends in progress, per source address ([`SOURCE_POOL`]).
    pub sources: Arc<Pool>,
    /// Key lookups before a body is read ([`keygate`]).
    pub keys: Arc<KeyGate>,
    pub known_keys: KeyCache,
    /// Kicks the delivery worker after an accept, and the letters' after a letter.
    pub wake: Arc<Notify>,
    pub letter_wake: Arc<Notify>,
}

impl ApiState {
    pub fn new(policy: Arc<dyn PolicyClient>, spool: Arc<Spool>, wake: Arc<Notify>) -> Self {
        Self {
            policy,
            spool,
            sends: Pool::new(SEND_POOL),
            letters: Pool::new(LETTER_POOL),
            sources: Pool::new(SOURCE_POOL),
            keys: KeyGate::new(GATE_LIMITS),
            known_keys: KeyCache::default(),
            wake,
            letter_wake: Arc::default(),
        }
    }

    /// The handle of the worker that sends letters.
    pub fn with_letters(mut self, wake: Arc<Notify>) -> Self {
        self.letter_wake = wake;
        self
    }
}

pub fn router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/v1/send", post(send::send))
        .route("/healthz", get(|| async { "ok" }))
        .route(PATH_CAPABILITIES, get(capabilities))
        .with_state(state)
}

/// What this edge can do, for the server on this machine before the first mailbox. Nobody outside is
/// told: what the proxy passes on names whom it is from.
async fn capabilities(headers: HeaderMap) -> Response {
    if headers.contains_key("x-forwarded-for") {
        return StatusCode::NOT_FOUND.into_response();
    }
    capabilities_text(EDGE_CAPABILITIES).into_response()
}

/// The tenant-facing error body: `{"error": message, "code": code}`.
pub(crate) fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        axum::Json(json!({ "error": message, "code": code })),
    )
        .into_response()
}
