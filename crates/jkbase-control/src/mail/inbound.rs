//! The server's side of inbound mail (M4, docs/managed-mail-design.md §4(b), §4(g)): the routes
//! the MX edge calls on the mail-edge socket ([`jkbase_common::mail_inbound`] has the wire), and
//! the [`InboundHost`] seam through which `jkbase-server` reads a project's live rules, wakes its
//! app and POSTs to it.
//!
//! Statuses, as for the outbound routes ([`super::edge`]): 200 = done (or already done); 409 =
//! can never apply, stop retrying; 400 = malformed; 5xx = try again later. A delivery's outcome
//! travels in the 200 body ([`DeliverResponse`]), so the edge tells "the app said retry" from
//! "the socket broke".
//!
//! P0-MAIL-7: only the server signs. The signature covers the ledger's own record of the envelope
//! (not what the deliver call claims), and the message's hash is checked against the body here.

use crate::store::{InboundSettle, InboundState, Store, split_recipient};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_inbound::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

use super::deliver_body::{self, BODY_READ};
use super::edge::MAX_EDGE_BODY;
use super::mailbox_deliver::{self, MailboxHost};
use super::mailbox_inbound;
use super::mailbox_places::Places;

/// Deliveries the server runs at once (each may wake a VM and wait on its app).
pub const DELIVER_CONCURRENCY: usize = 8;
/// How long a delivery waits for a slot before telling the edge to retry.
const DELIVER_SLOT_WAIT: Duration = Duration::from_secs(5);
/// Longest stored failure reason.
const MAX_REASON: usize = 200;

/// What the app answered, or why it couldn't be asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppOutcome {
    Status(u16),
    /// Couldn't wake it, connect, or get an answer in time.
    Unreachable(String),
}

/// The host side: a project's deployed state and its VM. `jkbase-server` implements it.
#[async_trait::async_trait]
pub trait InboundHost: Send + Sync {
    /// The live deployment's `[mail.inbound]` (its `_mail.json`), or `None` when it takes no mail.
    /// Read on every call, so a deploy or rollback changes the rules at once.
    fn live_inbound(&self, project_id: &str) -> Option<MailInboundConfig>;
    /// Wake the project's app and POST `body` to `route` with `headers`.
    async fn post_to_app(
        &self,
        project_id: &str,
        route: &str,
        headers: Vec<(&'static str, String)>,
        body: Bytes,
    ) -> AppOutcome;
    /// The `mx.{domain}` certificate chain and key, PEM, once issued.
    fn mx_tls(&self) -> Option<(String, String)>;
}

pub struct InboundEdge {
    pub store: Store,
    pub host: Arc<dyn InboundHost>,
    /// `m.{domain}`: recipients under `unsub.{suffix}` are jkbase's own ([`platform_rcpt`]).
    pub mail_suffix: String,
    /// The app's; a mailbox's delivery has a place of its own.
    pub deliveries: Semaphore,
    /// Managed mailboxes are on. Off, a mailbox's address is answered as if there were none; what
    /// was accepted before is kept.
    pub mailboxes: bool,
    /// Without it mail for mailboxes stays with the edge.
    pub mailbox_host: Option<Arc<dyn MailboxHost>>,
    pub(super) places: Places,
    /// The clock (tests pin it).
    pub now: fn() -> u64,
}

impl InboundEdge {
    pub fn new(store: Store, host: Arc<dyn InboundHost>, mail_suffix: &str) -> Self {
        Self {
            store,
            host,
            mail_suffix: mail_suffix.to_string(),
            deliveries: Semaphore::new(DELIVER_CONCURRENCY),
            mailboxes: false,
            mailbox_host: None,
            places: Places::default(),
            now: crate::auth::timestamp,
        }
    }
}

#[cfg(test)]
impl InboundEdge {
    /// As a letter on its way into a mailbox has it, until it is dropped.
    pub(crate) async fn place_of(&self, t: &MailboxTarget) -> impl Drop + use<> {
        struct Has<T>(#[allow(dead_code)] T);
        impl<T> Drop for Has<T> {
            fn drop(&mut self) {}
        }
        Has(self.places.take(t).await)
    }

    /// As after a try that took a VM this long, and brought nothing.
    pub(crate) fn was_slow(&self, mbx_id: &str, time: std::time::Duration) {
        self.places.took(mbx_id, time, false);
    }
}

/// The inbound routes, to merge into [`super::edge::edge_router`]. Only the deliver route takes
/// a message-sized body.
pub fn inbound_router(state: Arc<InboundEdge>) -> Router {
    let small = Router::new()
        .route(PATH_INBOUND_RCPT, post(rcpt))
        .route(PATH_INBOUND_RESERVE, post(reserve))
        .route(PATH_INBOUND_RELEASE, post(release))
        .route(PATH_INBOUND_ACCEPTED, post(accepted))
        .route(PATH_INBOUND_FAILED, post(failed))
        .route(PATH_MX_TLS, post(mx_tls))
        .layer(DefaultBodyLimit::max(MAX_EDGE_BODY))
        .with_state(state.clone());
    let deliver = Router::new()
        .route(PATH_INBOUND_DELIVER, post(deliver))
        .layer(DefaultBodyLimit::max(MAX_DELIVER_BODY))
        .with_state(state);
    small.merge(deliver)
}

fn store_error(what: &str, e: anyhow::Error) -> Response {
    tracing::error!(error = %e, what, "mail inbound request failed");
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

fn clip(reason: &str) -> String {
    let mut r: String = reason.chars().filter(|c| !c.is_control()).collect();
    if r.len() > MAX_REASON {
        let mut end = MAX_REASON;
        while !r.is_char_boundary(end) {
            end -= 1;
        }
        r.truncate(end);
    }
    r
}

/// A recipient under `unsub.{suffix}` (§4(l)), or `None` for any other. A mailto unsubscribe is
/// taken only for a token that verifies now; a made-up one costs a read transaction
/// ([`Store::lookup_unsub_token`]) and is `550` like any unknown recipient. `unsub.` is under the
/// reserved suffix, so no tenant's domain can be shadowed here.
fn platform_rcpt(
    store: &Store,
    mail_suffix: &str,
    recipient: &str,
) -> anyhow::Result<Option<RcptResponse>> {
    use jkbase_common::mail_marketing::{LookupResponse, UnsubRcpt, classify_unsub_rcpt};
    let platform = |action| RcptResponse::Platform {
        action,
        max_size: MAX_PLATFORM_MESSAGE_BYTES,
    };
    let unknown = RcptResponse::Reject {
        reason: RcptReject::UnknownRecipient,
    };
    Ok(Some(match classify_unsub_rcpt(recipient, mail_suffix) {
        UnsubRcpt::NotOurs => return Ok(None),
        UnsubRcpt::Discard => platform(PlatformRcpt::Discard),
        UnsubRcpt::Reject => unknown,
        UnsubRcpt::Token(token) => match store.lookup_unsub_token(&token)? {
            LookupResponse::Found { .. } => platform(PlatformRcpt::Unsubscribe { token }),
            LookupResponse::Unknown => unknown,
        },
    }))
}

async fn rcpt(State(st): State<Arc<InboundEdge>>, Json(req): Json<RcptRequest>) -> Response {
    let s = st.clone();
    let res = blocking("rcpt", move || {
        if let Some(r) = platform_rcpt(&s.store, &s.mail_suffix, &req.recipient)? {
            return Ok(r);
        }
        if let Some(r) = mailbox_inbound::rcpt(&s, &req.recipient)? {
            return Ok(r);
        }
        s.store
            .mail_inbound_rcpt(&req.recipient, (s.now)(), &|p| s.host.live_inbound(p))
    })
    .await;
    match res {
        Ok(r) => Json(r).into_response(),
        Err(r) => r,
    }
}

/// 200 with the answer; 409 for a request the edge never makes.
async fn reserve(
    State(st): State<Arc<InboundEdge>>,
    Json(r): Json<InboundReserveRequest>,
) -> Response {
    let s = st.clone();
    let res = blocking("reserve", move || {
        if let Some(answer) = mailbox_inbound::reserve(&s, &r)? {
            return Ok(answer);
        }
        s.store
            .reserve_mail_inbound(&r.in_id, &r.recipients, (s.now)(), &|p| {
                s.host.live_inbound(p)
            })
    })
    .await;
    match res {
        Ok(Some(a)) => Json(a).into_response(),
        Ok(None) => StatusCode::CONFLICT.into_response(),
        Err(r) => r,
    }
}

async fn release(
    State(st): State<Arc<InboundEdge>>,
    Json(r): Json<InboundReleaseRequest>,
) -> Response {
    let s = st.clone();
    let res = blocking("release", move || {
        // One message is for mailboxes or for apps.
        match r.mailboxes.as_slice() {
            [] => s.store.release_mail_inbound(&r.in_id),
            from => s.store.release_mailbox_inbound(&r.in_id, from),
        }
    });
    match res.await {
        Ok(_) => StatusCode::OK.into_response(),
        Err(r) => r,
    }
}

async fn accepted(State(st): State<Arc<InboundEdge>>, Json(r): Json<AcceptedReport>) -> Response {
    let s = st.clone();
    match blocking("accepted", move || {
        if r.recipients.iter().any(|a| a.mailbox.is_some()) {
            return s.store.record_mailbox_inbound_accepted(&r, (s.now)());
        }
        s.store
            .record_mail_inbound_accepted(&r, (s.now)(), &|p| s.host.live_inbound(p))
    })
    .await
    {
        Ok(true) => StatusCode::OK.into_response(),
        Ok(false) => StatusCode::CONFLICT.into_response(),
        Err(r) => r,
    }
}

async fn failed(
    State(st): State<Arc<InboundEdge>>,
    Json(r): Json<InboundFailedReport>,
) -> Response {
    let s = st.clone();
    let res = blocking("failed", move || {
        let state = failed_state(&r.reason, (s.now)());
        s.store
            .settle_mail_inbound(&r.in_id, &r.project_id, &r.recipient, state)
    })
    .await;
    match res {
        Ok(InboundSettle::Applied | InboundSettle::AlreadyDone) => StatusCode::OK.into_response(),
        Ok(InboundSettle::Unknown) => StatusCode::CONFLICT.into_response(),
        Err(r) => r,
    }
}

async fn mx_tls(State(st): State<Arc<InboundEdge>>, Json(_): Json<MxTlsRequest>) -> Response {
    match st.host.mx_tls() {
        Some((cert_chain_pem, key_pem)) => Json(MxTlsResponse {
            cert_chain_pem,
            key_pem,
        })
        .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn failed_state(reason: &str, at: u64) -> InboundState {
    InboundState::Failed {
        reason: clip(reason),
        at,
    }
}

/// Why a copy can't be delivered now, decided from the store before the app is asked.
enum Prepared {
    Ready {
        route: String,
        secret: String,
        envelope_from: String,
        recipient: String,
        remote_ip: String,
    },
    Done(DeliverResponse),
}

async fn deliver(State(st): State<Arc<InboundEdge>>, req: axum::extract::Request) -> Response {
    let begun = tokio::time::Instant::now();
    let (meta, message) = match deliver_body::head(req.into_body()).await {
        Ok(read) => read,
        Err(answer) => return answer,
    };
    if let Some(mailbox) = meta.mailbox.clone() {
        return mailbox_deliver::deliver(&st, mailbox, meta, message, begun).await;
    }
    // The slot comes before the message: that is up to 25 MiB, and only the slots' holders may have
    // one in memory, however many connections the edge opens.
    let Ok(Ok(_permit)) = tokio::time::timeout(DELIVER_SLOT_WAIT, st.deliveries.acquire()).await
    else {
        return retry("busy");
    };
    // Bounded in time too, so a slow upload can't sit on a slot.
    let message = match message.read(&meta.body_sha256, BODY_READ).await {
        Ok(message) => message,
        Err(answer) => return answer,
    };
    let s = st.clone();
    let m = meta.clone();
    let prepared = match blocking("deliver", move || prepare(&s, &m)).await {
        Ok(Some(p)) => p,
        Ok(None) => return StatusCode::CONFLICT.into_response(),
        Err(r) => return r,
    };
    let (route, secret, envelope_from, recipient, remote_ip) = match prepared {
        Prepared::Done(r) => return Json(r).into_response(),
        Prepared::Ready {
            route,
            secret,
            envelope_from,
            recipient,
            remote_ip,
        } => (route, secret, envelope_from, recipient, remote_ip),
    };
    let timestamp = (st.now)();
    // Exactly the header values sent (printable ASCII), so the app's check sees what we signed.
    let (envelope_from, recipient, auth_results, remote_ip, in_id) = (
        header_value(&envelope_from),
        header_value(&recipient),
        header_value(&meta.auth_results),
        header_value(&remote_ip),
        header_value(&meta.in_id),
    );
    let fields = SignedFields {
        id: &in_id,
        timestamp,
        envelope_from: &envelope_from,
        recipient: &recipient,
        auth_results: &auth_results,
        remote_ip: &remote_ip,
        body_sha256: &meta.body_sha256,
    };
    let Some(signature) = sign(secret.as_bytes(), &fields) else {
        return settle(&st, &meta, failed_state("unsignable envelope", timestamp)).await;
    };
    let headers = vec![
        ("content-type", "message/rfc822".to_string()),
        (HDR_FROM, envelope_from),
        (HDR_TO, recipient),
        (HDR_ID, in_id),
        (HDR_AUTH, auth_results),
        (HDR_REMOTE_IP, remote_ip),
        (HDR_TIMESTAMP, timestamp.to_string()),
        (HDR_SIGNATURE, signature),
    ];
    let outcome = st
        .host
        .post_to_app(&meta.project_id, &route, headers, message)
        .await;
    let now = (st.now)();
    match classify(&outcome) {
        Classified::Delivered => settle(&st, &meta, InboundState::Delivered { at: now }).await,
        Classified::Retry(why) => {
            tracing::info!(in_id = %meta.in_id, project = %meta.project_id, why = %why,
                "inbound delivery deferred");
            retry(&why)
        }
        Classified::Failed(why) => {
            tracing::info!(in_id = %meta.in_id, project = %meta.project_id, why = %why,
                "inbound delivery refused by the app");
            settle(&st, &meta, failed_state(&why, now)).await
        }
    }
}

enum Classified {
    Delivered,
    Retry(String),
    Failed(String),
}

/// 2xx delivered; 408, 429 and 5xx (and any transport failure) retry; any other answer is final.
fn classify(o: &AppOutcome) -> Classified {
    match *o {
        AppOutcome::Status(s) if (200..300).contains(&s) => Classified::Delivered,
        AppOutcome::Status(s) if s == 408 || s == 429 || s >= 500 => {
            Classified::Retry(format!("app answered {s}"))
        }
        AppOutcome::Status(s) => Classified::Failed(format!("app answered {s}")),
        AppOutcome::Unreachable(ref e) => Classified::Retry(clip(e)),
    }
}

pub(super) fn retry(why: &str) -> Response {
    Json(DeliverResponse::retry(clip(why))).into_response()
}

/// For a mailbox's copy, when it was no fault of its own.
pub(super) fn retry_soon(why: &str) -> Response {
    let (reason, soon) = (clip(why), true);
    Json(DeliverResponse::Retry { reason, soon }).into_response()
}

/// Record a final outcome and answer with it. A copy someone else settled first answers with
/// what that settled it as, so the edge drops it either way.
async fn settle(st: &Arc<InboundEdge>, meta: &DeliverMeta, state: InboundState) -> Response {
    let s = st.clone();
    let m = meta.clone();
    let answer = match &state {
        InboundState::Delivered { .. } => DeliverResponse::Delivered,
        InboundState::Failed { reason, .. } => DeliverResponse::Failed {
            reason: reason.clone(),
        },
        _ => DeliverResponse::Failed {
            reason: "unknown".into(),
        },
    };
    match blocking("deliver settle", move || {
        s.store
            .settle_mail_inbound(&m.in_id, &m.project_id, &m.recipient, state)
    })
    .await
    {
        Ok(_) => Json(answer).into_response(),
        Err(r) => r,
    }
}

/// The store's half of a delivery. `None` = no such copy (409).
fn prepare(st: &InboundEdge, meta: &DeliverMeta) -> anyhow::Result<Option<Prepared>> {
    let Some(row) = st
        .store
        .get_mail_inbound(&meta.in_id, &meta.project_id, &meta.recipient)?
    else {
        return Ok(None);
    };
    let now = (st.now)();
    match &row.state {
        InboundState::Queued => {}
        InboundState::Delivered { .. } => {
            return Ok(Some(Prepared::Done(DeliverResponse::Delivered)));
        }
        InboundState::Failed { reason, .. } => {
            return Ok(Some(Prepared::Done(DeliverResponse::Failed {
                reason: reason.clone(),
            })));
        }
        InboundState::Unknown => {
            return Ok(Some(Prepared::Done(DeliverResponse::Failed {
                reason: "unknown state".into(),
            })));
        }
    }
    // The recipient must still be this project's, and still taken by its live rules: a domain
    // that changed hands, or inbound turned off, since the message was accepted means drop it.
    let gone = |why: &str| -> anyhow::Result<Option<Prepared>> {
        let reason = clip(why);
        st.store.settle_mail_inbound(
            &row.in_id,
            &row.project_id,
            &row.recipient,
            failed_state(&reason, now),
        )?;
        Ok(Some(Prepared::Done(DeliverResponse::Failed { reason })))
    };
    let Some((local, domain)) = split_recipient(&row.recipient) else {
        return gone("bad recipient");
    };
    let owner = match st.store.get_mail_domain(&domain)? {
        Some(md)
            if md.status != crate::store::MailDomainStatus::Unknown
                && st.store.mail_domain_is_apps(&md)? =>
        {
            md.project_id
        }
        _ => String::new(),
    };
    if owner != row.project_id {
        return gone("mail domain no longer this project's");
    }
    let Some(cfg) = st.host.live_inbound(&row.project_id) else {
        return gone("inbound mail turned off");
    };
    if !cfg.accepts(&local) {
        return gone("recipient no longer accepted");
    }
    // Mail approval revoked since it was accepted: held, not dropped, so approving again delivers
    // it. It waits at the edge (counted in the project's queued bytes) and expires there if the
    // approval doesn't come back inside the retry window. Checked after the tenant's own config,
    // so mail it no longer wants still bounces at once.
    if !st.store.mail_approved(&row.project_id)? {
        return Ok(Some(Prepared::Done(DeliverResponse::retry(
            "mail is not approved for this project",
        ))));
    }
    let Some(secret) = st.store.get_mail_inbound_secret(&row.project_id)? else {
        // Minted at deploy; until a deploy has put it in the app's env it can't verify anything.
        return Ok(Some(Prepared::Done(DeliverResponse::retry(
            "no signing secret yet (redeploy)",
        ))));
    };
    Ok(Some(Prepared::Ready {
        route: cfg.route,
        secret,
        envelope_from: row.envelope_from,
        recipient: row.recipient,
        remote_ip: row.remote_ip,
    }))
}
