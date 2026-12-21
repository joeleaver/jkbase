//! `PUT /projects/{id}/offsite-backup` — the platform operator turns a project's billed off-host
//! backup opt-in ([`crate::store::Project::offsite_backup`]) on or off. Operator-only, like the
//! L4 limits: the opt-in is billed, so a tenant can't grant it to itself. Managed databases, the
//! control store and the local object store are backed up whatever this says.

use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SetOffsiteBackupRequest {
    enabled: bool,
}

#[derive(Serialize)]
pub(super) struct OffsiteBackupResponse {
    project_id: String,
    offsite_backup: bool,
}

pub(super) async fn set_project_offsite_backup(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<SetOffsiteBackupRequest>,
) -> impl IntoResponse {
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("project '{id}' not found"),
            }),
        )
            .into_response()
    };
    // 404 rather than 403: a tenant learns nothing about which projects exist.
    if !state.is_admin_request(&headers) {
        return not_found();
    }
    match state.store.set_project_offsite_backup(&id, req.enabled) {
        Ok(true) => {
            info!(project_id = %id, enabled = req.enabled, "offsite backup opt-in set by the operator");
            Json(OffsiteBackupResponse {
                project_id: id.clone(),
                offsite_backup: req.enabled,
            })
            .into_response()
        }
        Ok(false) => not_found(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}
