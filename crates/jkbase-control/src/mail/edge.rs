//! The server's side of the mail-edge protocol (`jkbase_common::mail_edge`, design §3/D4): the
//! router `jkbase-server` serves on the edge's Unix socket, after its `SO_PEERCRED` check. Every
//! decision is the store's, in one transaction; this layer only adds the in-memory burst limiter,
//! wakes the provisioner when the gate pauses a stream, and maps outcomes to statuses.
//!
//! Statuses the edge relies on: 200 = done (or already done, so a retried report is harmless);
//! 409 = this report can never apply (unknown send, wrong state) — stop retrying it; 400 = a
//! malformed request; 5xx = try again later.

use super::policy::BURST_PER_MINUTE;
use crate::store::{AuthorizeCtx, ReportOutcome, Store};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use jkbase_common::mail_edge::*;
use jkbase_common::vm_role::VmRole;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Bound on the limiter's map: past this, entries from earlier minutes are dropped first.
const BURST_MAP_PRUNE_AT: usize = 4096;
/// Ledger retention sweep.
pub const LEDGER_GC_EVERY: Duration = Duration::from_secs(3600);
/// Largest protocol request body (an authorize carries at most 50 addresses).
pub const MAX_EDGE_BODY: usize = 64 * 1024;

/// Per-`mail_id` messages per UTC minute ([`BURST_PER_MINUTE`]). In memory: a restart forgives one
/// minute's burst, which the daily cap (durable) still bounds.
#[derive(Default)]
pub struct BurstLimiter {
    counts: HashMap<String, (u64, u32)>,
}

impl BurstLimiter {
    /// `true` = room, and the message is counted.
    pub fn admit(&mut self, mail_id: &str, now: u64) -> bool {
        let minute = now / 60;
        if self.counts.len() >= BURST_MAP_PRUNE_AT {
            self.counts.retain(|_, (m, _)| *m == minute);
        }
        let e = self
            .counts
            .entry(mail_id.to_string())
            .or_insert((minute, 0));
        if e.0 != minute {
            *e = (minute, 0);
        }
        if e.1 >= BURST_PER_MINUTE {
            return false;
        }
        e.1 += 1;
        true
    }
}

pub struct EdgeState {
    pub store: Store,
    /// jkbase's own mail zone (never a From domain).
    pub mail_suffix: String,
    /// The edge's web host (`mail.{domain}`): unsubscribe and confirmation links.
    pub web_host: String,
    /// Marketing messages name the mailto unsubscribe address (jkbase's inbound MX receives it).
    pub mailto: bool,
    /// This host's id: gateway submissions resolve their attested address among this host's VM
    /// allocations only (empty on single-node).
    pub host_id: String,
    /// Wakes the provisioner when the reputation gate pauses a stream.
    pub provision_kick: Arc<tokio::sync::Notify>,
    pub burst: Mutex<BurstLimiter>,
    /// Whether this build's mailboxes are switched on. Off, no mail VM is named to the edge.
    pub mailboxes: bool,
    /// Gateway submission tickets (`super::attest`): what a keyless send presents at `authorize`.
    pub tickets: Mutex<super::attest::TicketBook>,
    /// The clock (tests pin it).
    pub now: fn() -> u64,
}

impl EdgeState {
    pub fn new(store: Store, mail_suffix: &str, provision_kick: Arc<tokio::sync::Notify>) -> Self {
        Self {
            store,
            mail_suffix: mail_suffix.to_string(),
            web_host: default_web_host(mail_suffix),
            mailto: false,
            host_id: String::new(),
            mailboxes: false,
            provision_kick,
            burst: Mutex::new(BurstLimiter::default()),
            tickets: Mutex::new(Default::default()),
            now: crate::auth::timestamp,
        }
    }
}

/// `m.{domain}` → `mail.{domain}`, the host the proxy forwards to the edge.
fn default_web_host(mail_suffix: &str) -> String {
    format!(
        "mail.{}",
        mail_suffix.strip_prefix("m.").unwrap_or(mail_suffix)
    )
}

impl EdgeState {
    pub fn with_web_host(mut self, web_host: &str) -> Self {
        self.web_host = web_host.to_string();
        self
    }

    pub fn with_mailto(mut self, mailto: bool) -> Self {
        self.mailto = mailto;
        self
    }

    pub fn with_mailboxes(mut self, on: bool) -> Self {
        self.mailboxes = on;
        self
    }

    pub fn with_host_id(mut self, host_id: &str) -> Self {
        self.host_id = host_id.to_string();
        self
    }
}

pub fn edge_router(state: Arc<EdgeState>) -> Router {
    Router::new()
        .route(PATH_KEY, post(key))
        .route(PATH_AUTHORIZE, post(authorize))
        .route(PATH_RELEASE, post(release))
        .route(PATH_CHECK, post(check))
        .route(PATH_LETTER_RECIPIENT, post(letter_recipient))
        .route(PATH_SUBMITTED, post(submitted))
        .route(PATH_FAILED, post(failed))
        .route(PATH_EVENT, post(event))
        .route(PATH_HEALTH, post(health))
        .merge(super::edge_marketing::marketing_routes())
        .merge(super::mailbox_notices::notice_routes())
        .merge(super::letter_ids::letter_id_routes())
        .layer(axum::extract::DefaultBodyLimit::max(MAX_EDGE_BODY))
        .with_state(state)
}

fn store_error(what: &str, e: anyhow::Error) -> Response {
    tracing::error!(error = %e, what, "mail edge request failed");
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

pub(super) async fn blocking<T: Send + 'static>(
    what: &'static str,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Response> {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(store_error(what, e)),
        Err(e) => Err(store_error(what, e.into())),
    }
}

pub(super) fn report(outcome: ReportOutcome) -> Response {
    match outcome {
        ReportOutcome::Applied | ReportOutcome::AlreadyDone => StatusCode::OK.into_response(),
        ReportOutcome::Rejected => StatusCode::CONFLICT.into_response(),
    }
}

/// One read transaction; never reserves or counts anything (the edge bounds how often it asks).
/// `Known` only for a key whose project can send now (`Store::mail_key_sender`).
async fn key(State(st): State<Arc<EdgeState>>, Json(req): Json<KeyRequest>) -> Response {
    let s = st.clone();
    match blocking("key", move || s.store.mail_key_sender(&req.key_secret)).await {
        Ok(Some(k)) => Json(KeyResponse::Known {
            tenant_id: k.tenant_id,
            project_id: k.project_id,
        })
        .into_response(),
        Ok(None) => Json(KeyResponse::Unknown).into_response(),
        Err(r) => r,
    }
}

async fn authorize(
    State(st): State<Arc<EdgeState>>,
    Json(req): Json<AuthorizeRequest>,
) -> Response {
    // A gateway send: the peer comes from our own ticket book, taken out first so a ticket is
    // used once whatever the gate says. The edge has no other way to name an address.
    let gateway = match req.gateway_ticket.as_deref() {
        None => None,
        Some(t) => {
            let peer = st
                .tickets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .redeem(t, (st.now)());
            match peer {
                Some(p) => Some(p),
                None => {
                    return Json(AuthorizeResponse::Refused(Refusal {
                        code: RefusalCode::Unauthorized,
                        message: "the submission's attestation is unknown, used or expired".into(),
                    }))
                    .into_response();
                }
            }
        }
    };
    let s = st.clone();
    let res = blocking("authorize", move || {
        let now = (s.now)();
        let mut burst = |mail_id: &str| {
            s.burst
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .admit(mail_id, now)
        };
        // Which gate: the attested VM's role, never the request. Each refuses the other's VM.
        let role = gateway.as_ref().map(|p| p.owner.role);
        let ctx = AuthorizeCtx {
            now,
            mail_suffix: &s.mail_suffix,
            web_host: &s.web_host,
            mailto: s.mailto,
            host_id: &s.host_id,
            gateway,
            burst: &mut burst,
        };
        match role {
            Some(VmRole::Mail) => s.store.authorize_letter(&req, ctx),
            None | Some(VmRole::App | VmRole::Db) => s.store.authorize_mail_send(&req, ctx),
        }
    })
    .await;
    match res {
        Ok(r) => Json(r).into_response(),
        Err(r) => r,
    }
}

/// The ticket is used up by the question, as by a letter's.
async fn letter_recipient(
    State(st): State<Arc<EdgeState>>,
    Json(req): Json<LetterRecipientRequest>,
) -> Response {
    let now = (st.now)();
    let peer = st
        .tickets
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .redeem(&req.gateway_ticket, now);
    let Some(peer) = peer else {
        return Json(LetterRecipientResponse::Unknown).into_response();
    };
    let s = st.clone();
    match blocking("letter recipient", move || {
        s.store
            .letter_recipient(&peer, &s.host_id, &req.recipient, now)
    })
    .await
    {
        Ok(r) => Json(r).into_response(),
        Err(r) => r,
    }
}

async fn release(State(st): State<Arc<EdgeState>>, Json(req): Json<ReleaseRequest>) -> Response {
    let s = st.clone();
    match blocking("release", move || {
        s.store.release_mail_send(&req.send_id, (s.now)())
    })
    .await
    {
        Ok(o) => report(o),
        Err(r) => r,
    }
}

async fn check(State(st): State<Arc<EdgeState>>, Json(req): Json<CheckRequest>) -> Response {
    let s = st.clone();
    match blocking("check", move || {
        let (id, suffix, now) = (&req.send_id, &s.mail_suffix, (s.now)());
        match req.refused {
            true => s.store.check_refused_mail_send(id, suffix, now),
            false => s.store.check_mail_send(id, suffix, now),
        }
    })
    .await
    {
        Ok(r) => Json(r).into_response(),
        Err(r) => r,
    }
}

async fn submitted(State(st): State<Arc<EdgeState>>, Json(req): Json<SubmittedReport>) -> Response {
    let s = st.clone();
    let res = blocking("submitted", move || {
        let (id, now) = (&req.provider_message_id, (s.now)());
        if req.recipients.is_empty() {
            return s
                .store
                .submitted_mail_send(&req.send_id, &req.recipient, id, now);
        }
        let to: Vec<&str> = req.recipients.iter().map(String::as_str).collect();
        let written = req.message_id.as_deref();
        s.store
            .submitted_letter(&req.send_id, &to, id, written, now)
    })
    .await;
    match res {
        Ok(o) => report(o),
        Err(r) => r,
    }
}

async fn failed(State(st): State<Arc<EdgeState>>, Json(req): Json<FailedReport>) -> Response {
    let s = st.clone();
    match blocking("failed", move || {
        s.store.fail_mail_send(
            &req.send_id,
            req.recipient.as_deref(),
            &req.reason,
            (s.now)(),
        )
    })
    .await
    {
        Ok(o) => report(o),
        Err(r) => r,
    }
}

async fn event(State(st): State<Arc<EdgeState>>, Json(ev): Json<ProviderEvent>) -> Response {
    let s = st.clone();
    let applied = match blocking("event", move || s.store.apply_mail_event(&ev, (s.now)())).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    if let Some((project, stream)) = &applied.paused {
        tracing::warn!(project = %project, stream = stream.as_str(), "mail reputation gate paused a stream");
        st.provision_kick.notify_one();
    }
    Json(EventResponse {
        outcome: applied.outcome,
    })
    .into_response()
}

/// An empty write transaction: the store answers and takes a write, as applying an event needs.
/// The edge asks only when several projects' events are failing, at most once a round.
async fn health(State(st): State<Arc<EdgeState>>, Json(_): Json<HealthRequest>) -> Response {
    let s = st.clone();
    match blocking("health", move || s.store.mail_store_health()).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(r) => r,
    }
}

/// Ledger retention (sends 30 days, day rows 8, replay keys 29: `SNS_SEEN_RETENTION_SECS`; letters'
/// ids 400), hourly.
pub async fn ledger_gc_loop(store: Store) {
    loop {
        let s = store.clone();
        match tokio::task::spawn_blocking(move || {
            let now = crate::auth::timestamp();
            // Outbound sends, then (M4) the inbound ledger and its day counters (30 days / 8).
            Ok::<_, anyhow::Error>(s.gc_mail_ledger(now)? + s.gc_mail_inbound(now)?)
        })
        .await
        {
            Ok(Ok(n)) if n > 0 => tracing::info!(removed = n, "mail ledger gc"),
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::error!(error = %e, "mail ledger gc failed"),
            Err(e) => tracing::error!(error = %e, "mail ledger gc panicked"),
        }
        super::letter_ids::sweep(&store, crate::auth::timestamp()).await;
        tokio::time::sleep(LEDGER_GC_EVERY).await;
    }
}
