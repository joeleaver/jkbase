//! Managed-DB restore endpoints (owner-scoped): start one ([RB6]/[RB8]), and tell how the last one
//! went. The server binary drives the restore (`DbRestoreCallback`) and records its end.

use super::*;
use crate::store::{BackupStatus, DbRestore, RestoreStart, RestoreStatus};

#[derive(Deserialize)]
pub(super) struct RestoreRequest {
    backup_id: String,
}

/// A project's last restore, as its owner sees it.
#[derive(Serialize)]
struct DbRestoreResponse {
    restore_id: String,
    backup_id: String,
    status: RestoreStatus,
    started_at_ms: u64,
    ended_at_ms: Option<u64>,
    /// Why it failed. Partly the guest's words, cleaned and cut to length by the server.
    reason: Option<String>,
    /// It ended without an error, but the database may have skipped it.
    maybe_skipped: bool,
}

impl From<DbRestore> for DbRestoreResponse {
    fn from(r: DbRestore) -> Self {
        Self {
            restore_id: r.restore_id,
            backup_id: r.backup_id,
            status: r.status,
            started_at_ms: r.started_at_ms,
            ended_at_ms: r.ended_at_ms,
            reason: r.reason,
            maybe_skipped: r.maybe_skipped,
        }
    }
}

fn refuse(code: StatusCode, error: impl Into<String>) -> axum::response::Response {
    let error = error.into();
    (code, Json(ErrorResponse { error })).into_response()
}

/// `POST /projects/{id}/db/restore` — restore the managed DB from a backup. Owner-scoped.
/// The body carries only an opaque `backup_id`, resolved through the per-project catalog to
/// the server-authored object key ([RB6]) — a caller can never point restore at an arbitrary
/// blob. Refuses a backup that isn't `Complete` ([RB8]) or is known to be damaged, and a second
/// restore while one runs. Fires the server-side restore executor (host-push → in-guest untar → rhypedb
/// restore-on-boot) and answers at once; the caller polls [`last_db_restore`] for `restore_id`.
pub(super) async fn restore_db_backup(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(req): Json<RestoreRequest>,
) -> axum::response::Response {
    if let Err(e) = require_project_owner(&state, &tenant, &id) {
        return e.into_response();
    }
    let backup = match state.store.get_db_backup(&id, &req.backup_id) {
        Ok(Some(b)) => b,
        Ok(None) => {
            return refuse(
                StatusCode::NOT_FOUND,
                format!("backup '{}' not found", req.backup_id),
            );
        }
        Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if backup.status != BackupStatus::Complete {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "backup '{}' is not restorable (status: {:?})",
                req.backup_id, backup.status
            ),
        );
    }
    if backup.is_damaged() {
        let told = state.store.damaged_backup_told(&backup);
        return refuse(StatusCode::CONFLICT, told);
    }
    if let Some(refused) = start_refusal(&state, &id) {
        return refused;
    }
    // Before the restore goes on record: nothing would end it.
    let Some(cb) = state.db_restore_callback.clone() else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "restore is not available on this server",
        );
    };
    let row = match state
        .store
        .begin_db_restore(&id, &tenant.id, &req.backup_id)
    {
        Ok(RestoreStart::Started(row)) => row,
        Ok(RestoreStart::Busy) => {
            return refuse(
                StatusCode::CONFLICT,
                "a restore is already in progress for this project",
            );
        }
        Ok(RestoreStart::NoProject) => return refuse(StatusCode::NOT_FOUND, "project not found"),
        Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    info!(project = %id, backup_id = %req.backup_id, restore = %row.restore_id, "managed-db restore requested");
    // `status` is what CLIs older than `restore_id` were told.
    let answer = serde_json::json!({
        "status": "started",
        "backup_id": row.backup_id,
        "restore_id": row.restore_id,
        "limit_secs": jkbase_common::db_restore_limit(backup.size_bytes).as_secs(),
    });
    cb(id, row);
    (StatusCode::ACCEPTED, Json(answer)).into_response()
}

/// `GET /projects/{id}/db/restore` — the project's last restore, running or ended; `null` if none
/// is on record. Owner-scoped.
pub(super) async fn last_db_restore(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(e) = require_project_owner(&state, &tenant, &id) {
        return e.into_response();
    }
    match state.store.last_db_restore(&id) {
        Ok(row) => Json(row.map(DbRestoreResponse::from)).into_response(),
        Err(e) => refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}
