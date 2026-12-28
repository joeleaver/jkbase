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
    self as common, BilledSpan, DiskBackup, DiskPricing, KEPT_AFTER_OFF_DAYS, PRICING,
    SetDiskBackup,
};
use std::sync::atomic::Ordering;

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
    let not_offered = || {
        let error = "this server doesn't offer disk backups".to_string();
        Ok(Err((StatusCode::NOT_FOUND, error)))
    };
    let Some(before) = view(state, project, now).await? else {
        return not_offered();
    };
    // Also if they are on already: an off may land before this does.
    if req.enabled && !before.offered {
        return not_offered();
    }
    if req.enabled && !before.has_disk {
        let error = format!("project '{id}' has no data disk to back up");
        return Ok(Err((StatusCode::CONFLICT, error)));
    }
    let other_price = || {
        let error = "the price isn't the one you were shown: look at it again first";
        Ok(Err((StatusCode::CONFLICT, error.to_string())))
    };
    let agreed = match (req.enabled, req.micro_usd_per_gb_month) {
        (true, None) => return other_price(),
        (true, price) => price,
        (false, _) => None,
    };
    let generation = project.generation.as_deref().unwrap_or_default();
    let change = state.store.set_disk_backup(id, generation, agreed)?;
    match change {
        DiskBackupChange::OtherPrice => return other_price(),
        DiskBackupChange::None => {}
        DiskBackupChange::TurnedOn | DiskBackupChange::TurnedOff => {
            let owner = project.tenant_id.as_deref() == Some(&tenant.id);
            info!(
                project_id = %id, by = if owner { "owner" } else { "operator" },
                account = %tenant.id, price = ?agreed, ?change, "disk backups changed"
            );
        }
    }
    let after = view(state, project, now).await;
    Ok(Ok(answer(after, before, agreed.is_some(), now)))
}

/// What a change that was made answers with: how things stand `after` it or, if that can't be read or
/// there is nothing left to see, as they stood `before` but for the change, without a cost. Never
/// an error, which would say that nothing was changed.
fn answer(
    after: anyhow::Result<Option<DiskBackup>>,
    before: DiskBackup,
    on: bool,
    now: u64,
) -> DiskBackup {
    match after {
        Ok(Some(after)) => return after,
        // Turned off, and not on offer any more.
        Ok(None) => {}
        Err(e) => tracing::warn!(error = %e, "disk backups changed, but can't be read back"),
    }
    let pricing = if on { before.pricing } else { PRICING };
    let full_month = |bytes| pricing.full_month_micro_usd(bytes);
    DiskBackup {
        enabled: on,
        since_unix: on.then(|| before.since_unix.unwrap_or(now)),
        full_month_micro_usd: before
            .bytes_in_use
            .filter(|_| before.offered)
            .map(full_month),
        cost: None,
        pricing,
        last_attempt: before.last_attempt.filter(|_| on),
        ..before
    }
}

/// How `project`'s disk backups stand at `now`; `None` if there is nothing to tell.
pub(super) async fn view(
    state: &AppState,
    project: &Project,
    now: u64,
) -> anyhow::Result<Option<DiskBackup>> {
    let offered = state.disk_backups_offered.load(Ordering::Relaxed);
    let on = state.store.disk_backup_on(project)?;
    if !offered && on.is_none() {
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
    let pricing = on.map_or(PRICING, |on| DiskPricing::at(on.micro_usd_per_gb_month));
    let month = crate::store::month_bounds(now);
    // Unknown is said as that, not as nothing; and what they cost keeps nobody from turning them off.
    let spans = state.store.disk_billed(project, now);
    let billing_known = spans.is_ok();
    let spans = spans.unwrap_or_else(|e| {
        tracing::warn!(project_id = %project.id, error = %format!("{e:#}"), "disk backups' cost unavailable");
        Vec::new()
    });
    let billed = spans.iter().any(|s| s.until > month.0);
    let rest = on.and(bytes_in_use).map(|bytes| BilledSpan {
        bytes,
        micro_usd_per_gb_month: pricing.micro_usd_per_gb_month,
        from: now,
        until: month.1,
    });
    // On with a disk that can't be read: a figure without it would be too low.
    let known = billing_known && (on.is_none() || !has_disk || bytes_in_use.is_some());
    let cost = (offered && known && (on.is_some() || billed))
        .then(|| common::estimate(&spans, rest, month));
    Ok(Some(DiskBackup {
        offered,
        enabled: on.is_some(),
        since_unix: on.map(|on| on.since_unix),
        has_disk,
        bytes_in_use,
        full_month_micro_usd: bytes_in_use
            .filter(|_| offered)
            .map(|b| pricing.full_month_micro_usd(b)),
        cost,
        pricing,
        kept_after_off_days: KEPT_AFTER_OFF_DAYS,
        last_attempt: on.and_then(|on| on.last_attempt),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A change that was made is never answered with an error, whatever reading it back gives.
    #[test]
    fn a_change_made_is_answered_as_made() {
        let state = |since_unix: Option<u64>| DiskBackup {
            offered: true,
            enabled: since_unix.is_some(),
            since_unix,
            has_disk: true,
            bytes_in_use: Some(1),
            full_month_micro_usd: Some(1),
            cost: since_unix.map(|_| common::DiskCost::default()),
            pricing: PRICING,
            kept_after_off_days: KEPT_AFTER_OFF_DAYS,
            last_attempt: None,
        };
        let failed = || Err(anyhow::anyhow!("unreadable"));
        let read = answer(Ok(Some(state(Some(5)))), state(None), true, 9);
        assert_eq!(read, state(Some(5)));
        for (before, on, since) in [
            (None, true, Some(9)),
            (Some(5), true, Some(5)),
            (Some(5), false, None),
        ] {
            let a = answer(failed(), state(before), on, 9);
            let want = DiskBackup {
                cost: None,
                ..state(since)
            };
            assert_eq!(a, want);
        }
        // The last try stays what it was while on, and goes with them.
        let tried = DiskBackup {
            last_attempt: Some(common::DiskAttempt {
                at_unix: 7,
                failed: None,
            }),
            ..state(Some(5))
        };
        let on = answer(failed(), tried.clone(), true, 9);
        assert_eq!(on.last_attempt, tried.last_attempt);
        assert_eq!(answer(failed(), tried, false, 9).last_attempt, None);
        // Off, it is today's price again.
        let old = DiskBackup {
            pricing: DiskPricing::at(1),
            ..state(Some(5))
        };
        assert_eq!(answer(failed(), old.clone(), true, 9).pricing, old.pricing);
        assert_eq!(answer(Ok(None), old, false, 9), state(None));
    }
}
