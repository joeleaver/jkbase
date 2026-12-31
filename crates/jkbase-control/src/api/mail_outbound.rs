//! Managed mail (M2) outbound: the approval flow (D11), pauses, the owner's delivery log and
//! suppression list. Design: docs/managed-mail-design.md §4(f), §4(k).
//!
//! Owner routes are owner-scoped (another project answers 404); the request and the status are an
//! operator's too ([`mail_setup_for`]). Admin routes need the platform admin token and also answer
//! 404 without it, so they reveal nothing to a tenant.

use super::mail_operator::mail_setup_for;
use super::*;
use crate::mail::policy::{self, GATE_MIN_SENT, GATE_WINDOW_DAYS};
use crate::store::{
    LiftBy, MailOutbound, OutboundWrite, Pause, SendRecord, Suppression, SuppressionLift,
};
use jkbase_common::mail_edge::Stream;
use std::collections::BTreeMap;

const MAX_NOTE: usize = 500;
const LOG_DEFAULT: usize = 100;
const LOG_MAX: usize = 1000;

#[derive(Deserialize, Default)]
pub struct OutboundRequestBody {
    /// What the project sends, to whom, and how recipients opted in: the admin reads this.
    #[serde(default)]
    pub note: String,
}

#[derive(Serialize)]
pub struct StreamStatus {
    pub stream: Stream,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<Pause>,
    /// Today's recipient cap after warm-up, and how much of it is reserved.
    pub daily_cap: u64,
    pub reserved_today: u64,
    /// Rolling-window counts the reputation gate judges (recipients).
    pub window_days: u64,
    pub window_sent: u64,
    pub window_hard_bounces: u64,
    pub window_complaints: u64,
    /// The gate judges only once the window holds this many sends.
    pub gate_min_sent: u64,
}

#[derive(Serialize)]
pub struct OutboundStatus {
    pub project_id: String,
    /// `requested` | `approved`.
    pub state: &'static str,
    pub request_note: String,
    pub requested_unix: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_unix: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<Pause>,
    /// The platform-wide switch is on: nothing sends, whatever this project's state.
    pub platform_paused: bool,
    /// The project holds mail approval (MB2). Without it nothing sends, whatever `state` says:
    /// a revoked project keeps its outbound state for when it is approved again.
    pub mail_approved: bool,
    pub streams: Vec<StreamStatus>,
}

fn state_name(o: &MailOutbound) -> &'static str {
    match o.state {
        crate::store::OutboundState::Requested => "requested",
        crate::store::OutboundState::Approved => "approved",
        crate::store::OutboundState::Unknown => "unknown",
    }
}

/// Whether the project has the `personal` stream, to be shown and paused by name: with mailboxes,
/// or what they left at the provider. Without them a pause of it would only be an outbound row
/// that a build from before the stream can't read. One that is there is always shown.
fn has_personal(state: &AppState, o: &MailOutbound) -> anyhow::Result<bool> {
    if o.stream_paused.contains_key(&Stream::Personal) {
        return Ok(true);
    }
    if !state.mailboxes {
        return Ok(false);
    }
    let at_provider = state.store.get_mail_provisioned(&o.mail_id)?;
    Ok(
        at_provider.is_some_and(|p| p.streams.contains(&Stream::Personal))
            || state.store.mailbox_plane(&o.project_id)?.is_some(),
    )
}

fn status_of(state: &AppState, o: MailOutbound) -> anyhow::Result<OutboundStatus> {
    let now = crate::auth::timestamp();
    let ceiling = state.store.get_quota(&o.project_id)?.mail_sent_per_day;
    let mut streams = Vec::new();
    let mut shown = crate::mail::provision::PROVISIONED_STREAMS.to_vec();
    match has_personal(state, &o) {
        Ok(true) => shown.push(Stream::Personal),
        Ok(false) => {}
        // What the apps send is told all the same.
        Err(e) => tracing::error!(error = %e, project = %o.project_id, "mailboxes unreadable"),
    }
    for stream in shown {
        let (c, reserved_today) = state.store.mail_window_counts(&o.mail_id, stream, now)?;
        streams.push(StreamStatus {
            stream,
            paused: o.pause_for(stream).cloned(),
            daily_cap: policy::effective_daily_cap(ceiling, o.warmup_for(stream), now),
            reserved_today,
            window_days: GATE_WINDOW_DAYS,
            window_sent: c.sent,
            window_hard_bounces: c.hard_bounces,
            window_complaints: c.complaints,
            gate_min_sent: GATE_MIN_SENT,
        });
    }
    Ok(OutboundStatus {
        project_id: o.project_id.clone(),
        state: state_name(&o),
        request_note: o.request_note.clone(),
        requested_unix: o.requested_unix,
        approved_unix: o.approved_unix,
        paused: o.paused.clone(),
        platform_paused: state.store.get_global_mail_outbound()?.paused.is_some(),
        mail_approved: o.mail_approved,
        streams,
    })
}

fn status_response(state: &AppState, id: &str) -> Response {
    match state.store.get_mail_outbound(id) {
        Ok(Some(o)) => match status_of(state, o) {
            Ok(s) => Json(s).into_response(),
            Err(e) => internal_error(e),
        },
        Ok(None) => not_requested(id),
        Err(e) => internal_error(e),
    }
}

fn not_requested(id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: format!(
                "project '{id}' has not requested outbound mail (jkbase mail outbound request)"
            ),
        }),
    )
        .into_response()
}

/// A trimmed admin or tenant note, or `None` when it's too long or has control characters.
fn clean_note(note: &str) -> Option<String> {
    let note = note.trim();
    (note.len() <= MAX_NOTE && !note.chars().any(char::is_control)).then(|| note.to_string())
}

fn bad_note() -> Response {
    bad_request(format!(
        "note must be <= {MAX_NOTE} bytes and contain no control characters"
    ))
}

/// `POST /projects/{id}/mail/outbound` — ask the platform to approve sending (D11).
pub(super) async fn request_mail_outbound(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<OutboundRequestBody>,
) -> Response {
    let Some(owner) = mail_setup_for(&state, &tenant, &headers, &id, "ask to send") else {
        return project_not_found(&id);
    };
    let Some(note) = clean_note(&body.note) else {
        return bad_note();
    };
    match state
        .store
        .request_mail_outbound(&id, &owner.tenant_id, &note, crate::auth::timestamp())
    {
        Ok(OutboundWrite::ProjectGone) => project_not_found(&id),
        Ok(_) => {
            info!(project = %id, "mail outbound requested");
            status_response(&state, &id)
        }
        Err(e) => internal_error(e),
    }
}

/// `GET /projects/{id}/mail/outbound` — approval, pauses, today's cap and the gate's window.
pub(super) async fn get_mail_outbound(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if mail_setup_for(&state, &tenant, &headers, &id, "see the sending status").is_none() {
        return project_not_found(&id);
    }
    status_response(&state, &id)
}

#[derive(Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub failed: bool,
}

/// One send in the owner's log: envelope metadata only, never content.
#[derive(Serialize)]
pub struct LogEntry {
    pub send_id: String,
    pub key_id: String,
    pub stream: Stream,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<String>,
    pub from: String,
    pub recipients: Vec<String>,
    /// Not sent to: they bounced or complained while this send was queued.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suppressed: Vec<String>,
    /// Recipient → the provider's id for their copy.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sent: BTreeMap<String, String>,
    /// Recipient → why their copy never went.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub unsent: BTreeMap<String, String>,
    pub size: u64,
    pub created_unix: u64,
    #[serde(flatten)]
    pub state: crate::store::SendState,
    /// Why it hasn't gone yet, and since when.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<crate::store::Waiting>,
    /// Provider outcomes seen, `kind:recipient`.
    pub outcomes: Vec<String>,
}

impl From<SendRecord> for LogEntry {
    fn from(r: SendRecord) -> Self {
        LogEntry {
            send_id: r.send_id,
            key_id: r.key_id,
            stream: r.stream,
            list: r.list,
            from: r.from,
            recipients: r.recipients,
            suppressed: r.suppressed,
            sent: r.sent,
            unsent: r.unsent,
            size: r.size,
            created_unix: r.created_unix,
            state: r.state,
            waiting: r.waiting,
            outcomes: crate::store::provider_outcomes(r.outcomes),
        }
    }
}

/// `GET /projects/{id}/mail/log?limit=&failed=` — newest first.
pub(super) async fn list_mail_log(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Query(q): Query<LogQuery>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    let limit = q.limit.unwrap_or(LOG_DEFAULT).clamp(1, LOG_MAX);
    match state.store.list_mail_sends(&id, limit, q.failed) {
        Ok(rows) => Json(rows.into_iter().map(LogEntry::from).collect::<Vec<_>>()).into_response(),
        Err(e) => internal_error(e),
    }
}

/// `GET /projects/{id}/mail/suppressions`.
pub(super) async fn list_mail_suppressions(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    match state.store.list_mail_suppressions(&id) {
        Ok(rows) => Json::<Vec<Suppression>>(rows).into_response(),
        Err(e) => internal_error(e),
    }
}

fn not_suppressed() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: "address is not suppressed".into(),
        }),
    )
        .into_response()
}

/// `DELETE /projects/{id}/mail/suppressions/{address}` — the owner lifts a hard bounce (§4(k)):
/// the address is mailable again, and another hard bounce or complaint suppresses it again and
/// counts. A complaint answers 403: only an admin lifts it.
pub(super) async fn remove_mail_suppression(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    match state
        .store
        .lift_mail_suppression(&id, &address, LiftBy::Owner)
    {
        Ok(SuppressionLift::Lifted(_)) => {
            info!(project = %id, "mail suppression lifted");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(SuppressionLift::NotSuppressed) => not_suppressed(),
        Ok(SuppressionLift::AdminOnly) => (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "this address wasn't suppressed for a bounce (most likely its owner \
                        reported your mail as spam); only a platform operator can lift that"
                    .into(),
            }),
        )
            .into_response(),
        Err(e) => internal_error(e),
    }
}

// -- Admin --

fn admin_not_found(id: &str) -> Response {
    project_not_found(id)
}

/// `GET /mail/outbound` (admin) — every request and approval, for the review queue.
pub(super) async fn admin_list_mail_outbound(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let rows = match state.store.list_mail_outbound() {
        Ok(r) => r,
        Err(e) => return internal_error(e),
    };
    let mut out = Vec::with_capacity(rows.len());
    for o in rows {
        match status_of(&state, o) {
            Ok(s) => out.push(s),
            Err(e) => return internal_error(e),
        }
    }
    Json(out).into_response()
}

/// `POST /projects/{id}/mail/outbound/approve` (admin, D11).
pub(super) async fn admin_approve_mail_outbound(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return admin_not_found(&id);
    }
    match state
        .store
        .approve_mail_outbound(&id, crate::auth::timestamp())
    {
        Ok(OutboundWrite::NotRequested | OutboundWrite::ProjectGone) => not_requested(&id),
        Ok(OutboundWrite::MailNotApproved) => (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: format!(
                    "project '{id}' isn't approved for mail; approve that first \
                     (jkbase mail approval approve {id})"
                ),
            }),
        )
            .into_response(),
        Ok(w) => {
            if w == OutboundWrite::Done {
                info!(project = %id, "mail outbound approved");
            }
            // Publishes the domains' records and provisions the provider.
            state.mail.changed();
            status_response(&state, &id)
        }
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/suppressions/{address}/lift` (admin) — lifts any suppression,
/// complaints included, and answers with the row it removed.
pub(super) async fn admin_lift_mail_suppression(
    State(state): State<Arc<AppState>>,
    Path((id, address)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return admin_not_found(&id);
    }
    match state
        .store
        .lift_mail_suppression(&id, &address, LiftBy::Admin)
    {
        Ok(SuppressionLift::Lifted(s)) => {
            // The send names the recipient for an audit without putting the address in the log.
            info!(project = %id, reason = s.reason.as_str(), send = %s.send_id,
                "mail suppression lifted by an admin");
            Json(s).into_response()
        }
        Ok(SuppressionLift::NotSuppressed | SuppressionLift::AdminOnly) => not_suppressed(),
        Err(e) => internal_error(e),
    }
}

/// The streams that can be paused by name: a sender's, and `personal`, which no sender may name.
fn pausable<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Stream>, D::Error> {
    let Some(s) = Option::<String>::deserialize(d)? else {
        return Ok(None);
    };
    let personal = (s == Stream::Personal.as_str()).then_some(Stream::Personal);
    Stream::parse(&s)
        .or(personal)
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom(format!("unknown stream {s:?}")))
}

#[derive(Deserialize, Default)]
pub struct PauseBody {
    /// One stream; absent pauses (or unpauses) the whole project.
    #[serde(default, deserialize_with = "pausable")]
    pub stream: Option<Stream>,
    #[serde(default)]
    pub note: String,
}

/// `POST /projects/{id}/mail/outbound/pause` (admin).
pub(super) async fn admin_pause_mail_outbound(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<PauseBody>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return admin_not_found(&id);
    }
    let Some(note) = clean_note(&body.note) else {
        return bad_note();
    };
    if body.stream == Some(Stream::Personal) {
        let has = match state.store.get_mail_outbound(&id) {
            Ok(Some(o)) => has_personal(&state, &o),
            Ok(None) => return not_requested(&id),
            Err(e) => Err(e),
        };
        match has {
            Ok(true) => {}
            Ok(false) => {
                return bad_request(format!(
                    "project '{id}' has no mailboxes, so no personal stream to pause"
                ));
            }
            Err(e) => return internal_error(e),
        }
    }
    let now = crate::auth::timestamp();
    match state
        .store
        .pause_mail_outbound(&id, body.stream, &note, now)
    {
        Ok(OutboundWrite::NotRequested | OutboundWrite::ProjectGone) => not_requested(&id),
        Ok(_) => {
            info!(project = %id, stream = ?body.stream, "mail outbound paused");
            state.mail.changed();
            status_response(&state, &id)
        }
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/outbound/unpause` (admin). Lifting a gate pause restarts warm-up.
pub(super) async fn admin_unpause_mail_outbound(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<PauseBody>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return admin_not_found(&id);
    }
    let now = crate::auth::timestamp();
    match state.store.unpause_mail_outbound(&id, body.stream, now) {
        Ok(OutboundWrite::NotRequested | OutboundWrite::ProjectGone) => not_requested(&id),
        Ok(_) => {
            info!(project = %id, stream = ?body.stream, "mail outbound unpaused");
            state.mail.changed();
            status_response(&state, &id)
        }
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
pub struct GlobalPauseBody {
    pub paused: bool,
    #[serde(default)]
    pub note: String,
}

/// `POST /mail/pause` (admin) — the platform-wide kill switch (§4(f)).
pub(super) async fn admin_global_mail_pause(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<GlobalPauseBody>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(note) = clean_note(&body.note) else {
        return bad_note();
    };
    match state
        .store
        .set_global_mail_pause(body.paused, &note, crate::auth::timestamp())
    {
        Ok(()) => {
            tracing::warn!(paused = body.paused, "platform mail pause switched");
            state.mail.changed();
            Json(serde_json::json!({ "paused": body.paused })).into_response()
        }
        Err(e) => internal_error(e),
    }
}
