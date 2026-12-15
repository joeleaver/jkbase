//! Managed mail (M1) sending keys: `/projects/{id}/mail/keys…`. Owner-scoped; the `jkmk_` secret
//! is returned once, at creation, and only its fingerprint is stored.

use super::*;
use crate::store::MailKeyCreate;

#[derive(Deserialize)]
pub struct CreateMailKeyRequest {
    #[serde(default)]
    pub label: String,
}

/// Returned once, at creation: the only time the secret exists outside the caller.
#[derive(Serialize)]
pub struct MailKeyCreatedResponse {
    pub key_id: String,
    pub secret: String,
    pub label: String,
    pub created_unix: u64,
}

#[derive(Serialize)]
pub struct MailKeyResponse {
    pub key_id: String,
    pub label: String,
    pub created_unix: u64,
}

/// `POST /projects/{id}/mail/keys`.
pub(super) async fn create_mail_key(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(req): Json<CreateMailKeyRequest>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    let label = req.label.trim();
    if label.len() > 64 || label.chars().any(char::is_control) {
        return bad_request("label must be <= 64 bytes and contain no control characters");
    }
    match state.store.create_mail_key(&id, &tenant.id, label) {
        Ok(MailKeyCreate::Created(key, secret)) => {
            info!(project = %id, key_id = %key.key_id, "mail key created");
            (
                StatusCode::CREATED,
                Json(MailKeyCreatedResponse {
                    key_id: key.key_id,
                    secret,
                    label: key.label,
                    created_unix: key.created_unix,
                }),
            )
                .into_response()
        }
        Ok(MailKeyCreate::ProjectGone) => project_not_found(&id),
        Ok(MailKeyCreate::LimitReached) => conflict(format!(
            "mail key limit reached ({} per project)",
            crate::store::Store::MAX_MAIL_KEYS_PER_PROJECT
        )),
        Err(e) => {
            tracing::error!(error = %e, "mail key create failed");
            internal_error("internal error")
        }
    }
}

/// `GET /projects/{id}/mail/keys` — ids, labels and times; never secrets.
pub(super) async fn list_mail_keys(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    match state.store.list_mail_keys(&id) {
        Ok(keys) => Json(
            keys.into_iter()
                .map(|k| MailKeyResponse {
                    key_id: k.key_id,
                    label: k.label,
                    created_unix: k.created_unix,
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "mail key list failed");
            internal_error("internal error")
        }
    }
}

/// `DELETE /projects/{id}/mail/keys/{key_id}`.
pub(super) async fn revoke_mail_key(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, key_id)): Path<(String, String)>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    match state.store.delete_mail_key(&id, &key_id) {
        Ok(true) => {
            info!(project = %id, key_id = %key_id, "mail key revoked");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("mail key '{key_id}' not found"),
            }),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "mail key revoke failed");
            internal_error("internal error")
        }
    }
}
