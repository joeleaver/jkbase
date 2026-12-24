//! `POST /projects/{id}/backup/disk`: a project's owner, or the operator, turns the billed backups
//! of its data disk on or off; and how they stand, for `GET /projects/{id}/backup`.
//!
//! **Only an account's own login gets here.** A push token or an object-store key can't change what
//! its owner pays, nor can a deploy: the setting isn't in `jkbase.toml`.
//!
//! While [`AppState::disk_backups_offered`] is off there is nothing to see or to turn on. Backups
//! turned on before it went off are still shown, unpriced, and can be turned off.

use super::*;
use crate::store::DiskBackupChange;
use jkbase_common::disk_backup::{
    self as common, DiskBackup, KEPT_AFTER_OFF_DAYS, PRICING, SetDiskBackup,
};

const DAY: u64 = 86_400;

pub(super) async fn set_project_disk_backup(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<SetDiskBackup>,
) -> Response {
    let project = match backup::readable(&state, &tenant, &id, &headers) {
        Ok(p) => p,
        Err(refused) => return refused.into_response(),
    };
    match set(&state, &tenant, &project, req).await {
        Ok(Ok(shown)) => Json(shown).into_response(),
        Ok(Err((status, error))) => (status, Json(ErrorResponse { error })).into_response(),
        Err(e) => internal_error(e),
    }
}

type Refused = (StatusCode, String);

async fn set(
    state: &AppState,
    tenant: &Tenant,
    project: &Project,
    req: SetDiskBackup,
) -> anyhow::Result<Result<DiskBackup, Refused>> {
    let id = project.id.as_str();
    let now = auth::timestamp();
    let Some(before) = view(state, project, now).await? else {
        let error = "this server doesn't offer disk backups".to_string();
        return Ok(Err((StatusCode::NOT_FOUND, error)));
    };
    if req.enabled && !before.enabled {
        if !before.has_disk {
            let error = format!("project '{id}' has no data disk to back up");
            return Ok(Err((StatusCode::CONFLICT, error)));
        }
        if req.micro_usd_per_gb_month != Some(PRICING.micro_usd_per_gb_month) {
            let error = "the price isn't the one you were shown: look at it again first";
            return Ok(Err((StatusCode::CONFLICT, error.into())));
        }
    }
    let generation = project.generation.as_deref().unwrap_or_default();
    let change = state.store.set_disk_backup(id, generation, req.enabled)?;
    if change != DiskBackupChange::None {
        let owner = project.tenant_id.as_deref() == Some(&tenant.id);
        info!(
            project_id = %id, by = if owner { "owner" } else { "operator" }, account = %tenant.id,
            price = PRICING.micro_usd_per_gb_month, ?change, "disk backups changed"
        );
    }
    view(state, project, now)
        .await?
        // Turned off, and not on offer any more.
        .map_or_else(|| Ok(Ok(off(before))), |v| Ok(Ok(v)))
}

fn off(before: DiskBackup) -> DiskBackup {
    DiskBackup {
        enabled: false,
        since_unix: None,
        ..before
    }
}

/// How `project`'s disk backups stand at `now`; `None` if there is nothing to tell.
pub(super) async fn view(
    state: &AppState,
    project: &Project,
    now: u64,
) -> anyhow::Result<Option<DiskBackup>> {
    let offered = state.disk_backups_offered;
    let since_unix = state.store.disk_backup_since(project)?;
    if !offered && since_unix.is_none() {
        return Ok(None);
    }
    let data_dir = state.deploy_dir.parent().unwrap_or(&state.deploy_dir);
    let (dir, id) = (data_dir.to_path_buf(), project.id.clone());
    let read = move || jkbase_common::storage::app_disk_bytes(&dir, &id);
    let (has_disk, bytes_in_use) = match tokio::task::spawn_blocking(read).await? {
        Ok(bytes) => (bytes.is_some(), bytes),
        Err(e) => {
            tracing::warn!(project_id = %project.id, error = %e, "data disk's size unavailable");
            (true, None)
        }
    };
    let start = crate::store::month_start_epoch(now);
    // The first second of next month: any day 32 days on lies in it.
    let month = (start, crate::store::month_start_epoch(start + 32 * DAY));
    let spans = state.store.disk_billed(project, now)?;
    let billed = spans.iter().any(|s| s.until > start);
    let ahead = since_unix.and(bytes_in_use).unwrap_or(0);
    // On with a disk that can't be read: a figure without it would be too low.
    let known = since_unix.is_none() || !has_disk || bytes_in_use.is_some();
    let cost = (offered && known && (since_unix.is_some() || billed))
        .then(|| common::estimate(&spans, ahead, now, month));
    Ok(Some(DiskBackup {
        offered,
        enabled: since_unix.is_some(),
        since_unix,
        has_disk,
        bytes_in_use,
        full_month_micro_usd: bytes_in_use
            .filter(|_| offered)
            .map(|b| common::cost_micro_usd(u128::from(b), 1)),
        cost,
        pricing: PRICING,
        kept_after_off_days: KEPT_AFTER_OFF_DAYS,
    }))
}
