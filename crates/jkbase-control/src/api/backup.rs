//! `GET /projects/{id}/backup`: what of a project is backed up off this server, how much of its
//! owner's limit is used, and whether files wait; `GET /projects/{id}/backup/waiting`: which,
//! a page at a time.
//!
//! Owner-or-operator only, as `slow_tier_usage`: a project that isn't the caller's answers the
//! same 404 as one that doesn't exist. The limit is the owner's, all its projects together, so
//! it tells of projects other than this one; whoever is ever let see a project without owning
//! it must not be shown it.
//!
//! Every read is of bounded cost, but may open the project's index: a tenant's are rationed
//! ([`AppState::backup_limiter`]), whichever of its projects they name, or none.

use super::*;
use crate::store::{BackupCopy, CopySchedule, LedgerOwner, LimitLevel};
use jkbase_backup::ItemKind;
use jkbase_common::backup::{
    BackedUp, BackupLimit, BackupSummary, CopyTimes, WAITING_PAGE_DEFAULT, WAITING_PAGE_MAX,
    WaitingWhy,
};

pub(super) async fn get_project_backup(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    let project = match readable(&state, &tenant, &id, &headers) {
        Ok(p) => p,
        Err(refused) => return refused.into_response(),
    };
    match summary(&state, &project, auth::timestamp()).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => internal_error(e),
    }
}

#[derive(Deserialize)]
pub(super) struct WaitingQuery {
    cursor: Option<String>,
    limit: Option<usize>,
}

pub(super) async fn get_project_backup_waiting(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<WaitingQuery>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(refused) = readable(&state, &tenant, &id, &headers) {
        return refused.into_response();
    }
    let limit = q
        .limit
        .unwrap_or(WAITING_PAGE_DEFAULT)
        .clamp(1, WAITING_PAGE_MAX);
    let Some(os) = state.objectstore.as_ref() else {
        return Json(jkbase_common::backup::WaitingFilesPage::default()).into_response();
    };
    match os.backup_waiting(&id, q.cursor.as_deref(), limit).await {
        Ok(page) => Json(page).into_response(),
        Err(WaitingRefused::BadCursor) => bad_request("not a cursor this server gave"),
        Err(WaitingRefused::Failed(e)) => internal_error(e),
    }
}

/// `id`, if the caller may read its backup state now (module docs).
fn readable(
    state: &AppState,
    tenant: &Tenant,
    id: &str,
    headers: &axum::http::HeaderMap,
) -> std::result::Result<Project, (StatusCode, Json<ErrorResponse>)> {
    let refuse = |status, error| Err((status, Json(ErrorResponse { error })));
    let is_admin = state.is_admin_request(headers);
    if !is_admin && !state.backup_limiter.try_take(&tenant.id) {
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "too many backup requests; try again in a moment".into(),
        );
    }
    match state.store.get_project(id) {
        Ok(Some(p)) if is_admin || p.tenant_id.as_deref() == Some(&tenant.id) => Ok(p),
        _ => refuse(StatusCode::NOT_FOUND, format!("project '{id}' not found")),
    }
}

/// The summary at `now`. A control-store error fails the request; the files' figures failing
/// leaves them out, never at 0: "nothing waits" must be true when said.
async fn summary(state: &AppState, project: &Project, now: u64) -> anyhow::Result<BackupSummary> {
    let id = project.id.as_str();
    let files = match state.objectstore.as_ref() {
        Some(os) => os.backup_files(id).await,
        None => Ok(None),
    };
    let on = !matches!(files, Ok(None));
    let mut files = files.unwrap_or_else(|e| {
        tracing::warn!(project_id = %id, error = %e, "waiting files' figures unavailable");
        None
    });
    let mut limit = None;
    if on {
        let owner = LedgerOwner::of(project.tenant_id.as_deref(), id);
        let u = state.store.backup_usage(owner, now)?;
        let full = u.state.level == LimitLevel::Full;
        // Since a restart no pass may have asked for room yet, but there is none.
        if let Some(f) = files.as_mut().filter(|_| full)
            && f.why == Some(WaitingWhy::Queued)
        {
            f.why = Some(WaitingWhy::LimitReached);
        }
        limit = Some(BackupLimit {
            used_bytes: u.used().bytes,
            used_files: u.used().files,
            replaced_bytes: u.tail.bytes,
            limit_bytes: u.limit.bytes,
            limit_files: u.limit.files,
            used_percent: u.percent(),
            full_since_unix: full.then_some(u.state.since),
        });
    }
    Ok(BackupSummary {
        project_id: id.to_string(),
        on,
        items: items(state, project, now)?,
        limit,
        files,
    })
}

/// The live items of the project's own incarnation: one deleted under the same name may have
/// been another tenant's.
fn items(state: &AppState, project: &Project, now: u64) -> anyhow::Result<Vec<BackedUp>> {
    let mut out = Vec::new();
    for (id, item) in state.store.list_backup_items(&project.id)? {
        if item.retired_unix.is_some()
            || Some(&item.project_generation) != project.generation.as_ref()
        {
            continue;
        }
        let nightly = state
            .store
            .good_backup_copy(&id, CopySchedule::Nightly, now)?;
        let hourly = state
            .store
            .good_backup_copy(&id, CopySchedule::Hourly, now)?;
        let newest = state.store.latest_backup_copy(&id, None, now)?;
        out.push(BackedUp {
            kind: match item.kind {
                ItemKind::Database => "database",
                ItemKind::Mail => "mail",
                ItemKind::Disk => "disk",
                ItemKind::Files => "files",
            }
            .into(),
            since_unix: item.created_unix,
            nightly: nightly.as_ref().map(times),
            hourly: hourly.as_ref().map(times),
            newer_copy_bad: newest.is_some_and(|c| c.verdict.is_some_and(|v| !v.good)),
        });
    }
    out.sort_by(|a, b| a.kind.cmp(&b.kind));
    Ok(out)
}

fn times(c: &BackupCopy) -> CopyTimes {
    CopyTimes {
        data_unix: c.taken_unix,
        finished_unix: c.sent_unix,
        checked_unix: c.verdict.as_ref().map(|v| v.checked_unix),
    }
}
