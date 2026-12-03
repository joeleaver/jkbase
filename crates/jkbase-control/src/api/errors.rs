//! Error responses and the ownership guards shared by every handler.

use super::*;

#[derive(Serialize)]
pub struct ErrorResponse {
    pub error: String,
}

/// Typed deploy error carried inside `anyhow::Error` so `do_deploy` keeps its
/// `anyhow::Result` (and all its `?`), while the handler can downcast this case
/// to HTTP 402. Everything else stays 500.
#[derive(Debug)]
pub(super) struct QuotaExceeded(pub(super) String);

impl std::fmt::Display for QuotaExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for QuotaExceeded {}

/// Authorize that `tenant` owns project `id`, returning the project or a ready
/// HTTP error response (404 if missing/foreign, 500 on store error).
type ApiError = (StatusCode, Json<ErrorResponse>);

pub(super) fn require_project_owner(state: &AppState, tenant: &Tenant, id: &str) -> Result<Project, ApiError> {
    match state.store.get_project(id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => Ok(p),
        Ok(Some(_)) | Ok(None) => Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("project '{id}' not found"),
            }),
        )),
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )),
    }
}

// -- domain helpers --

pub(super) fn owns_project(state: &AppState, tenant: &Tenant, id: &str) -> bool {
    matches!(state.store.get_project(id), Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id))
}

pub(super) fn project_not_found(id: &str) -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: format!("'{id}' not found"),
        }),
    )
        .into_response()
}

pub(super) fn bad_request(msg: impl Into<String>) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse { error: msg.into() }),
    )
        .into_response()
}

/// A verify whose DNS lookup itself failed: retryable, and NOT a verdict on the tenant's
/// records. The cause is logged, not echoed.
pub(super) fn dns_unavailable(e: &anyhow::Error) -> axum::response::Response {
    tracing::warn!(error = %e, "domain verification DNS lookup failed");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse {
            error: "DNS lookup failed; try verifying again shortly".into(),
        }),
    )
        .into_response()
}

pub(super) fn internal_error(e: impl std::fmt::Display) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: e.to_string(),
        }),
    )
        .into_response()
}
