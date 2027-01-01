//! The operator's view of the VMs that an earlier release started, and what the operator may do about them:
//! replace one now, or put that off for a project. Nobody else is told that there are any: every answer to
//! another is a 404, given before anything of the request is read. It goes with the last of them.

use super::*;
use crate::store::{DeferralSet, EARLIER_DEFERRAL_MAX_SECS};
use jkbase_common::earlier_vms::{DEFERRAL_MAX_DAYS, DeferEarlier, EarlierDeferred, EarlierVms};

const DAY: u64 = 86_400;
const _: () = assert!(DEFERRAL_MAX_DAYS as u64 * DAY == EARLIER_DEFERRAL_MAX_SECS);

/// Why a VM wasn't replaced.
#[derive(Debug, PartialEq, Eq)]
pub enum EarlierMoveError {
    /// It was left as it is, for this reason.
    Refused(String),
    /// It was begun, and no new VM runs.
    Failed(String),
}

/// The server's side of it (jkbase-server `earlier_moves`).
#[async_trait::async_trait]
pub trait EarlierVmsOnHost: Send + Sync {
    async fn list(&self) -> anyhow::Result<EarlierVms>;
    /// Goes on to its end if the caller is gone.
    async fn move_now(&self, vm: &str) -> Result<(), EarlierMoveError>;
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/earlier-vms", get(list))
        .route("/earlier-vms/{vm}/move", post(move_now))
        .route(
            "/earlier-vms/deferrals/{project}",
            axum::routing::put(defer).delete(end_deferral),
        )
}

fn refuse(status: StatusCode, error: impl Into<String>) -> Response {
    let error = error.into();
    (status, Json(ErrorResponse { error })).into_response()
}

fn starting() -> Response {
    let error = "the server just started; try again in a minute";
    refuse(StatusCode::SERVICE_UNAVAILABLE, error)
}

/// `GET /earlier-vms`
async fn list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(host) = state.earlier_vms.get() else {
        return starting();
    };
    match host.list().await {
        Ok(all) => Json(all).into_response(),
        Err(e) => internal_error(e),
    }
}

/// `POST /earlier-vms/{vm}/move`: 200 once the new VM runs, 409 with the reason if nothing was done.
async fn move_now(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(vm): Path<String>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(host) = state.earlier_vms.get() else {
        return starting();
    };
    match host.move_now(&vm).await {
        Ok(()) => Json(serde_json::json!({ "moved": vm })).into_response(),
        Err(EarlierMoveError::Refused(why)) => refuse(
            StatusCode::CONFLICT,
            format!("{vm} is left as it is: {why}"),
        ),
        Err(EarlierMoveError::Failed(why)) => {
            refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{vm}: {why}"))
        }
    }
}

/// `PUT /earlier-vms/deferrals/{project}`: from now on, instead of what was set before.
async fn defer(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(project): Path<String>,
    body: Bytes,
) -> Response {
    // Before the body is parsed: its errors name the fields.
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let days = match serde_json::from_slice::<DeferEarlier>(&body) {
        Ok(req) => req.days,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let before = state.store.earlier_deferral(&project);
    let now = auth::timestamp();
    let until = now + u64::from(days) * DAY;
    match state.store.set_earlier_deferral(&project, until, now) {
        Ok(DeferralSet::Set) => {
            // One that couldn't be read is replaced all the same.
            let before = before.ok().flatten().map(|d| d.until_unix);
            info!(%project, until, ?before, "its VMs of an earlier release are deferred by the operator");
            Json(EarlierDeferred {
                project,
                until_unix: Some(until),
            })
            .into_response()
        }
        Ok(DeferralSet::NoSuchProject) => {
            refuse(StatusCode::NOT_FOUND, format!("no project '{project}'"))
        }
        Ok(DeferralSet::BadEnd) => refuse(
            StatusCode::BAD_REQUEST,
            format!("a deferral lasts 1 to {DEFERRAL_MAX_DAYS} days; it can be renewed"),
        ),
        Err(e) => internal_error(e),
    }
}

/// `DELETE /earlier-vms/deferrals/{project}`, also of one that can't be read.
async fn end_deferral(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(project): Path<String>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.store.clear_earlier_deferral(&project) {
        Ok(true) => {
            info!(%project, "the deferral of its VMs of an earlier release is ended by the operator");
            Json(serde_json::json!({ "cleared": project })).into_response()
        }
        Ok(false) => refuse(
            StatusCode::NOT_FOUND,
            format!("nothing is deferred for '{project}'"),
        ),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
#[path = "earlier_vms_tests.rs"]
mod tests;
