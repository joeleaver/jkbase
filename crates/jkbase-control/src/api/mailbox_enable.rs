//! Managed mailboxes: switching them on for a project, and whether that would work now, so that the
//! console offers it only then. Both say the same sentence.

use super::first_mailbox::OPERATOR_ENABLES;
use super::mail_approval::not_approved;
use super::mail_operator::mail_setup_for;
use super::mailboxes::{answer, no_mailboxes, plane_status};
use super::*;
use crate::store::{EnableRefusal, PlaneEnable, PlaneState};
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;

/// The same with the switch off as without memory for one more: how full the host is, is the
/// operator's to know.
const NOT_NOW: &str = "mailboxes can't be switched on now. That isn't about your project: try again \
                       later, or ask a jkbase operator";

pub(super) fn routes() -> Router<Arc<AppState>> {
    let plane = get(get_mailbox_plane).post(enable_mailbox_plane);
    Router::new().route("/projects/{id}/mail/plane", plane)
}

/// The 404 of a project without mailboxes.
#[derive(Serialize)]
struct NoPlane {
    error: String,
    /// Why it can't have them now; left out if it can.
    #[serde(skip_serializing_if = "Option::is_none")]
    cannot_enable: Option<String>,
}

/// `GET /projects/{id}/mail/plane`
async fn get_mailbox_plane(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(owner) = mail_setup_for(&state, &tenant, &headers, &id, "see whether it has mailboxes") else {
        return project_not_found(&id);
    };
    let plane = match state.store.mailbox_plane(&id) {
        Ok(p) => p,
        Err(e) => return internal_error(e),
    };
    let stopped = |s| matches!(s, PlaneState::Off | PlaneState::Revoked);
    let cannot_enable = match &plane {
        Some(p) if !stopped(p.state) => None,
        _ => match cannot_enable(&state, &owner.tenant_id, &id) {
            Ok(why) => why,
            Err(e) => return internal_error(e),
        },
    };
    match plane {
        Some(p) => {
            let mut status = plane_status(&p, state.mailboxes);
            status.cannot_enable = cannot_enable;
            Json(status).into_response()
        }
        None => {
            let error = no_mailboxes(&id);
            let none = NoPlane {
                error,
                cannot_enable,
            };
            (StatusCode::NOT_FOUND, Json(none)).into_response()
        }
    }
}

fn cannot_enable(state: &AppState, tenant_id: &str, id: &str) -> anyhow::Result<Option<String>> {
    if !state.mailboxes {
        return Ok(Some(NOT_NOW.into()));
    }
    let (budget, now) = (state.mail_vm_budget_mib, crate::auth::timestamp());
    let no = state.store.enable_refusal(id, tenant_id, budget, now)?;
    Ok(no.map(|r| refused(id, r).1))
}

/// `POST /projects/{id}/mail/plane`: give the project mailboxes. Repeating it changes nothing.
/// Until the platform's first mailbox it takes the operator's token too.
async fn enable_mailbox_plane(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(owner) = mail_setup_for(&state, &tenant, &headers, &id, "switch mailboxes on") else {
        return project_not_found(&id);
    };
    if !state.mailboxes {
        return answer(StatusCode::SERVICE_UNAVAILABLE, NOT_NOW);
    }
    let (budget, now) = (state.mail_vm_budget_mib, crate::auth::timestamp());
    let (store, operator) = (&state.store, state.is_admin_request(&headers));
    match store.enable_mailboxes_by(&id, &owner.tenant_id, operator, budget, now) {
        Ok(PlaneEnable::Enabled(p)) => {
            // Its letters' stream at the provider.
            state.mail.changed();
            Json(plane_status(&p, state.mailboxes)).into_response()
        }
        Ok(PlaneEnable::Already(p)) => Json(plane_status(&p, state.mailboxes)).into_response(),
        Ok(PlaneEnable::Refused(r)) => {
            if let EnableRefusal::NoRoom {
                reserved_mib,
                budget_mib,
            } = r
            {
                tracing::warn!(
                    project = %id, reserved_mib, budget_mib, needs_mib = MAIL_VM_SHARE_MIB,
                    "mailboxes refused: over --mail-vm-budget-mib"
                );
            }
            let (status, why) = refused(&id, r);
            answer(status, why)
        }
        Err(e) => internal_error(e),
    }
}

fn refused(id: &str, r: EnableRefusal) -> (StatusCode, String) {
    match r {
        EnableRefusal::ProjectGone => (StatusCode::NOT_FOUND, format!("'{id}' not found")),
        EnableRefusal::NotApproved => (StatusCode::FORBIDDEN, not_approved(id)),
        EnableRefusal::First => (StatusCode::FORBIDDEN, OPERATOR_ENABLES.into()),
        EnableRefusal::TooManyDeleted { again_unix } => {
            let at = again_unix.try_into().ok();
            let at = at.and_then(|t| chrono::DateTime::from_timestamp(t, 0));
            let at = at.map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string());
            let why = format!(
                "this project's mailboxes were deleted {} times within {} days, so it can't have new \
                 ones before {}. To stop mailboxes for a while, switch them off instead of deleting \
                 them (jkbase mail mailboxes disable)",
                Store::MAX_PLANES_DELETED,
                Store::PURGED_KEPT_SECS / (24 * 3600),
                at.as_deref().unwrap_or("later"),
            );
            (StatusCode::CONFLICT, why)
        }
        EnableRefusal::NoRoom { .. } => (StatusCode::SERVICE_UNAVAILABLE, NOT_NOW.into()),
    }
}
