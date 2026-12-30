//! Managed mail: the per-project mail approval (MB2; design §4(f)). A tenant may ask for it and
//! see where it stands; only a platform admin grants or revokes it. Admin routes need the admin
//! token and answer 404 without it, like the outbound ones (`mail_outbound`).

use super::*;
use crate::store::{ApprovalWrite, MailApproval, MailApprovalState};

#[derive(Deserialize, Default)]
pub struct ApprovalNoteBody {
    /// Tenant: what the project would use mail for. Admin: why it was approved or revoked.
    #[serde(default)]
    pub note: String,
}

#[derive(Serialize)]
pub struct ApprovalStatus {
    pub project_id: String,
    /// `requested` | `approved` | `revoked` | `unknown`.
    pub state: &'static str,
    pub request_note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_unix: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_unix: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_unix: Option<u64>,
}

/// The admin's view also carries the admin note (a tenant never sees it).
#[derive(Serialize)]
pub struct AdminApprovalStatus {
    #[serde(flatten)]
    pub status: ApprovalStatus,
    /// Who owns the project now: an approval goes to its current owner, so an operator checks
    /// this is who asked (a slug can change hands between request and approve).
    pub tenant_id: String,
    pub admin_note: String,
}

fn state_name(s: MailApprovalState) -> &'static str {
    match s {
        MailApprovalState::Requested => "requested",
        MailApprovalState::Approved => "approved",
        MailApprovalState::Revoked => "revoked",
        MailApprovalState::Unknown => "unknown",
    }
}

fn status_of(a: &MailApproval) -> ApprovalStatus {
    ApprovalStatus {
        project_id: a.project_id.clone(),
        state: state_name(a.state),
        request_note: a.request_note.clone(),
        requested_unix: a.requested_unix,
        approved_unix: a.approved_unix,
        revoked_unix: a.revoked_unix,
    }
}

fn admin_status_of(a: &MailApproval) -> AdminApprovalStatus {
    AdminApprovalStatus {
        status: status_of(a),
        tenant_id: a.tenant_id.clone(),
        admin_note: a.admin_note.clone(),
    }
}

/// The answer a tenant gets for any mail setup on a project that isn't mail-approved.
pub(super) fn mail_not_approved(id: &str) -> Response {
    let error = not_approved(id);
    (StatusCode::FORBIDDEN, Json(ErrorResponse { error })).into_response()
}

pub(super) fn not_approved(id: &str) -> String {
    format!(
        "mail isn't enabled for project '{id}': a jkbase operator approves it first (ask with: \
         jkbase mail approval request --note \"what you'd use it for\")"
    )
}

fn no_approval(id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: format!("project '{id}' has no mail approval (jkbase mail approval request)"),
        }),
    )
        .into_response()
}

fn clean_note(note: &str) -> Option<String> {
    let note = note.trim();
    (note.len() <= crate::store::MAX_APPROVAL_NOTE && !note.chars().any(char::is_control))
        .then(|| note.to_string())
}

fn bad_note() -> Response {
    bad_request(format!(
        "note must be <= {} bytes and contain no control characters",
        crate::store::MAX_APPROVAL_NOTE
    ))
}

/// `GET /projects/{id}/mail/approval` — where the project's mail approval stands.
pub(super) async fn get_mail_approval(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    match state.store.get_mail_approval(&id) {
        Ok(Some(a)) => Json(status_of(&a)).into_response(),
        Ok(None) => no_approval(&id),
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/approval` — ask a platform admin to approve mail for the project.
/// Changes only the note on a project already approved, revoked or asking.
pub(super) async fn request_mail_approval(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(body): Json<ApprovalNoteBody>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    let Some(note) = clean_note(&body.note) else {
        return bad_note();
    };
    match state
        .store
        .request_mail_approval(&id, &tenant.id, &note, crate::auth::timestamp())
    {
        Ok(ApprovalWrite::ProjectGone) => project_not_found(&id),
        Ok(_) => {
            info!(project = %id, "mail approval requested");
            match state.store.get_mail_approval(&id) {
                Ok(Some(a)) => Json(status_of(&a)).into_response(),
                Ok(None) => project_not_found(&id),
                Err(e) => internal_error(e),
            }
        }
        Err(e) => internal_error(e),
    }
}

/// `GET /mail/approvals` (admin) — every request, approval and revocation.
pub(super) async fn admin_list_mail_approvals(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.store.list_mail_approvals() {
        Ok(rows) => Json(rows.iter().map(admin_status_of).collect::<Vec<_>>()).into_response(),
        Err(e) => internal_error(e),
    }
}

fn admin_answer(state: &AppState, id: &str) -> Response {
    match state.store.get_mail_approval(id) {
        Ok(Some(a)) => Json(admin_status_of(&a)).into_response(),
        Ok(None) => project_not_found(id),
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/approval/approve` (admin, MB2) — approve, or approve again after a
/// revoke. Republishes the project's verified domains and, if outbound was approved, provisions
/// and sends again.
pub(super) async fn admin_approve_mail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<ApprovalNoteBody>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return project_not_found(&id);
    }
    let Some(note) = clean_note(&body.note) else {
        return bad_note();
    };
    match state
        .store
        .approve_mail(&id, &note, crate::auth::timestamp())
    {
        Ok(ApprovalWrite::ProjectGone) => project_not_found(&id),
        Ok(w) => {
            if w == ApprovalWrite::Done {
                info!(project = %id, "mail approved");
            }
            state.mail.changed();
            admin_answer(&state, &id)
        }
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/approval/revoke` (admin) — stop all of the project's mail. Nothing is
/// deleted (design §4(f)): our records leave DNS, the provider tenant is torn down, sends and
/// new inbound are refused and queued inbound is held, until an approve restores it.
pub(super) async fn admin_revoke_mail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<ApprovalNoteBody>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return project_not_found(&id);
    }
    let Some(note) = clean_note(&body.note) else {
        return bad_note();
    };
    match state
        .store
        .revoke_mail(&id, &note, crate::auth::timestamp())
    {
        Ok(ApprovalWrite::ProjectGone) => project_not_found(&id),
        Ok(ApprovalWrite::NotApproved) => (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: format!("project '{id}' isn't approved for mail"),
            }),
        )
            .into_response(),
        Ok(w) => {
            if w == ApprovalWrite::Done {
                tracing::warn!(project = %id, "mail approval revoked");
            }
            state.mail.changed();
            admin_answer(&state, &id)
        }
        Err(e) => internal_error(e),
    }
}
