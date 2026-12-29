//! The ways back out of mailboxes (docs/managed-mailboxes-design.md §8.7): switch them off, which
//! deletes nothing, and delete their mail, with the project's name typed out. Both work while the
//! server's own switch is off, as all taking away does.

use super::mailboxes::{answer, not_enabled, plane_status};
use super::*;
use crate::store::{PlaneDelete, PlaneDisable, PlaneState, ProjectDelete};

/// `DELETE /projects/{id}/mail/plane`
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteMailBody {
    /// The project's id.
    #[serde(default)]
    pub confirm: String,
}

#[derive(Deserialize, Default)]
pub struct DeleteProjectQuery {
    /// Its mailboxes and their mail may go with it.
    #[serde(default)]
    pub delete_mailboxes: bool,
}

/// What a project's deletion answers while it has mail (409). By `code` a client knows it from other
/// conflicts; an older one shows `error`.
#[derive(Serialize)]
struct HasMail {
    error: String,
    code: &'static str,
    /// `null`: nobody can say how many.
    mailboxes: Option<usize>,
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/projects/{id}/mail/plane", delete(delete_mailbox_plane))
        .route(
            "/projects/{id}/mail/plane/disable",
            post(disable_mailbox_plane),
        )
}

/// `POST /projects/{id}/mail/plane/disable`. Repeating it changes nothing.
async fn disable_mailbox_plane(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    let now = crate::auth::timestamp();
    match state.store.disable_mailboxes(&id, &tenant.id, now) {
        Ok(PlaneDisable::Disabled(p)) => {
            // The keeper would, a round later. New sessions ask the store.
            if let Some(access) = state.mail_access.get() {
                access.close(&id);
            }
            info!(project_id = %id, "mailboxes switched off by their owner");
            Json(plane_status(&p, state.mailboxes)).into_response()
        }
        Ok(PlaneDisable::Already(p)) => Json(plane_status(&p, state.mailboxes)).into_response(),
        Ok(PlaneDisable::ProjectGone) => project_not_found(&id),
        Ok(PlaneDisable::NotEnabled) => not_enabled(&id),
        Ok(PlaneDisable::Unknown) => newer(),
        Err(e) => internal_error(e),
    }
}

fn newer() -> Response {
    answer(
        StatusCode::CONFLICT,
        "the mailboxes were last changed by a newer version of jkbase",
    )
}

/// `DELETE /projects/{id}/mail/plane`: for good. The keeper removes the VM and its disk; until then
/// new mailboxes of the project wait.
async fn delete_mailbox_plane(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(b): Json<DeleteMailBody>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    if b.confirm != id {
        return bad_request(format!(
            "nothing was deleted: `confirm` must be the project's id, '{id}'"
        ));
    }
    let now = crate::auth::timestamp();
    match state.store.delete_mailboxes(&id, &tenant.id, now) {
        Ok(PlaneDelete::Deleted(p)) => {
            // Their own log went with them.
            tracing::warn!(project_id = %id, tenant_id = %tenant.id, mbx_id = %p.mbx_id,
                "mailboxes and their mail deleted by their owner");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(PlaneDelete::NotOff(PlaneState::Unknown)) => newer(),
        Ok(PlaneDelete::NotOff(_)) => answer(
            StatusCode::CONFLICT,
            "nothing was deleted: switch the mailboxes off first (jkbase mail mailboxes disable)",
        ),
        Ok(PlaneDelete::ProjectGone) => project_not_found(&id),
        Ok(PlaneDelete::NotEnabled) => not_enabled(&id),
        Err(e) => internal_error(e),
    }
}

/// The first step of a project's deletion. `Err` is the answer: nothing was deleted.
pub(super) fn tombstone(state: &AppState, id: &str, mail_too: bool) -> Result<(), Box<Response>> {
    let mailboxes = match state.store.tombstone_project_with(id, mail_too) {
        Ok(ProjectDelete::Deleted(_)) => return Ok(()),
        Ok(ProjectDelete::NotFound) => return Err(Box::new(project_not_found(id))),
        Ok(ProjectDelete::HasMail(n)) => n,
        Err(e) => return Err(Box::new(internal_error(e))),
    };
    let has = match mailboxes {
        Some(1) => "1 mailbox".into(),
        Some(n) => format!("{n} mailboxes"),
        None => "mailboxes".to_string(),
    };
    let body = HasMail {
        error: format!(
            "nothing was deleted: project '{id}' has {has}, and all mail in them would be deleted \
             for good too. If that is what you want: jkbase project delete {id} --delete-mailboxes \
             (an older jkbase has to be updated first)"
        ),
        code: "has_mailboxes",
        mailboxes,
    };
    Err(Box::new((StatusCode::CONFLICT, Json(body)).into_response()))
}
