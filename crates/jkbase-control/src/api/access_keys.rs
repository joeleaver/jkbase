//! Object-store (S3) access keys and managed-DB reach-plane keys.

use super::*;

#[derive(Deserialize)]
pub struct CreateAccessKeyRequest {
    /// Optional human label (e.g. "ci", "backups"). Defaults to empty.
    #[serde(default)]
    pub label: String,
}

/// Returned ONCE, at creation — the only time the secret is ever exposed.
#[derive(Serialize)]
pub struct AccessKeyCreatedResponse {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub label: String,
    pub created_unix: u64,
}

/// Listing view of an access key — the secret is NEVER included.
#[derive(Serialize)]
pub struct AccessKeyResponse {
    pub access_key_id: String,
    pub label: String,
    pub created_unix: u64,
}

/// `POST /projects/{id}/access-keys` — mint an S3 access key for the project's
/// object store. Owner-scoped. The secret is shown once in the response and is not
/// retrievable afterwards.
pub(super) async fn issue_access_key(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(req): Json<CreateAccessKeyRequest>,
) -> impl IntoResponse {
    match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => {}
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("project '{id}' not found"),
                }),
            )
                .into_response();
        }
    }

    // The label is cosmetic, but it's tenant-controlled and shown back in the
    // console, so keep it short and free of control characters.
    let label = req.label.trim();
    if label.len() > 64 || label.bytes().any(|b| b.is_ascii_control()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "label must be <= 64 chars and contain no control characters".to_string(),
            }),
        )
            .into_response();
    }

    match state.store.create_access_key(&id, &tenant.id, label) {
        Ok(key) => {
            info!(project = %id, access_key_id = %key.access_key_id, "object-store access key issued");
            (
                StatusCode::CREATED,
                Json(AccessKeyCreatedResponse {
                    access_key_id: key.access_key_id,
                    secret_access_key: key.secret_key,
                    label: key.label,
                    created_unix: key.created_unix,
                }),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// `GET /projects/{id}/access-keys` — list the project's access keys (ids + labels,
/// never secrets). Owner-scoped.
pub(super) async fn list_access_keys(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => {}
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("project '{id}' not found"),
                }),
            )
                .into_response();
        }
    }

    match state.store.list_access_keys(&id) {
        Ok(keys) => {
            let out: Vec<AccessKeyResponse> = keys
                .into_iter()
                .map(|k| AccessKeyResponse {
                    access_key_id: k.access_key_id,
                    label: k.label,
                    created_unix: k.created_unix,
                })
                .collect();
            Json(out).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// `DELETE /projects/{id}/access-keys/{akid}` — revoke one access key. Owner-scoped
/// and key-scoped (the store only removes it if it belongs to this project).
pub(super) async fn revoke_access_key(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, akid)): Path<(String, String)>,
) -> impl IntoResponse {
    match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => {}
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("project '{id}' not found"),
                }),
            )
                .into_response();
        }
    }

    match state.store.delete_access_key(&id, &akid) {
        Ok(true) => {
            info!(project = %id, access_key_id = %akid, "object-store access key revoked");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("access key '{akid}' not found"),
            }),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// Returned ONCE, at creation — the only time a managed-DB key's secret is exposed.
/// The owner pastes `{access_key_id, secret}` into the reach-plane sidecar / client.
#[derive(Serialize)]
pub struct DbKeyCreatedResponse {
    pub access_key_id: String,
    pub secret: String,
    pub label: String,
    pub created_unix: u64,
}

/// Listing view of a managed-DB key — only the fingerprint exists at rest, so there is
/// no secret to surface here even in principle.
#[derive(Serialize)]
pub struct DbKeyResponse {
    pub access_key_id: String,
    pub label: String,
    pub created_unix: u64,
}

/// `POST /projects/{id}/db-keys` — mint an owner-held managed-DB reach-plane key.
/// Owner-scoped. The 240-bit secret is shown once here and never retrievable after
/// (the store persists only its sha256 fingerprint).
pub(super) async fn issue_db_key(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(req): Json<CreateAccessKeyRequest>,
) -> impl IntoResponse {
    match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => {}
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("project '{id}' not found"),
                }),
            )
                .into_response();
        }
    }

    let label = req.label.trim();
    if label.len() > 64 || label.bytes().any(|b| b.is_ascii_control()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "label must be <= 64 chars and contain no control characters".to_string(),
            }),
        )
            .into_response();
    }

    match state.store.create_db_access_key(&id, &tenant.id, label) {
        Ok((key, secret)) => {
            info!(project = %id, access_key_id = %key.access_key_id, "managed-db access key issued");
            (
                StatusCode::CREATED,
                Json(DbKeyCreatedResponse {
                    access_key_id: key.access_key_id,
                    secret,
                    label: key.label,
                    created_unix: key.created_unix,
                }),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// `GET /projects/{id}/db-keys` — list the project's managed-DB keys (ids + labels,
/// never secrets). Owner-scoped.
pub(super) async fn list_db_keys(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => {}
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("project '{id}' not found"),
                }),
            )
                .into_response();
        }
    }

    match state.store.list_db_access_keys(&id) {
        Ok(keys) => {
            let out: Vec<DbKeyResponse> = keys
                .into_iter()
                .map(|k| DbKeyResponse {
                    access_key_id: k.access_key_id,
                    label: k.label,
                    created_unix: k.created_unix,
                })
                .collect();
            Json(out).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// `DELETE /projects/{id}/db-keys/{akid}` — revoke one managed-DB key. Owner-scoped and
/// key-scoped (the store only removes it if it belongs to this project). NB: this
/// invalidates new connections; tearing down LIVE reach-plane relays on revoke is the
/// edge's job ([R5]) and lands with the serve-side ingress.
pub(super) async fn revoke_db_key(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, akid)): Path<(String, String)>,
) -> impl IntoResponse {
    match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => {}
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("project '{id}' not found"),
                }),
            )
                .into_response();
        }
    }

    match state.store.delete_db_access_key(&id, &akid) {
        Ok(true) => {
            info!(project = %id, access_key_id = %akid, "managed-db access key revoked");
            // [R5] Drop any LIVE relay this key authorized — revocation must mean "out now".
            if let Some(cb) = &state.db_revoke_callback {
                cb(DbRevokeScope::Key(akid.clone()));
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("db key '{akid}' not found"),
            }),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}
