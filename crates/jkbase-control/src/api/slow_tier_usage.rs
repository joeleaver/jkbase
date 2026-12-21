//! `GET /projects/{id}/slow-tier`: one project's slow tier as its owner sees it — stored bytes
//! (moved vs not yet moved, and moved copies' local bytes still awaiting release), budget and
//! read cap, reads this month, the early-delete ledger and the month's estimated cost, priced from `jkbase_common::slow_tier::PRICING` here so no client
//! carries its own copy of the price.
//!
//! Owner-or-operator only. Every tenant is hostile: a project that isn't the caller's answers
//! the same 404 as one that doesn't exist, so the route can't be used to probe ids, and nothing
//! here reads another project's figures — the owner totals are the caller's own.

use super::*;
use jkbase_common::slow_tier::{self, EstimateInputs, SlowStored, SlowTierSummary};

const DAY: u64 = 86_400;

pub(super) async fn get_project_slow_tier(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    let is_admin = state.is_admin_request(&headers);
    let project = match state.store.get_project(&id) {
        Ok(Some(p)) if is_admin || p.tenant_id.as_deref() == Some(&tenant.id) => p,
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("project '{id}' not found"),
                }),
            )
                .into_response();
        }
    };
    match summary(&state, &project, auth::timestamp()).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// The summary at `now`. A store error fails the request rather than showing a figure of 0: a
/// cost that reads low is worse than none. For the same reason, object-store figures that are
/// unavailable leave `stored` and `estimate` out (`null`), never counted as 0 bytes.
async fn summary(
    state: &AppState,
    project: &crate::store::Project,
    now: u64,
) -> anyhow::Result<SlowTierSummary> {
    let id = project.id.as_str();
    let limits = state.store.get_quota(id)?;
    let month_start = crate::store::month_start_epoch(now);
    // The first second of next month: any day 32 days on lies in it.
    let month_end = crate::store::month_start_epoch(month_start + 32 * DAY);
    let read_bytes = state
        .store
        .sum_month_to_date(id, month_start)?
        .slow_read_bytes;
    let owner = crate::store::LedgerOwner::of(project.tenant_id.as_deref(), id);
    let early_rows = state.store.project_early_delete_rows(owner, id, now)?;
    // Display only: the service's own error is logged and the figures are left out, and with
    // them the estimate (see `slow_tier::estimate`): unavailable, never a partial total.
    let stored = match state.objectstore.as_ref() {
        Some(os) => match os.slow_usage(id).await {
            Ok(u) => Some(SlowStored {
                moved_bytes: u.moved_bytes,
                pending_bytes: u.pending_bytes,
                objects: u.objects,
                pending_objects: u.pending_objects,
                awaiting_release_bytes: u.awaiting_release_bytes,
                owner_in_force_bytes: u.owner_in_force_bytes,
                owner_cap_bytes: u.owner_cap_bytes,
            }),
            Err(e) => {
                tracing::warn!(project_id = %id, error = %e, "slow-tier usage unavailable");
                None
            }
        },
        None => None,
    };
    let live_bytes = stored.map(|s| s.moved_bytes.saturating_add(s.pending_bytes));
    let (estimate, early_delete) = slow_tier::estimate(&EstimateInputs {
        live_bytes,
        read_bytes,
        early_deletes: &early_rows,
        now,
        month_start,
        month_end,
    });
    Ok(SlowTierSummary {
        project_id: id.to_string(),
        enabled: limits.slow_storage_bytes_max > 0,
        budget_bytes: limits.slow_storage_bytes_max,
        read_cap_bytes_per_month: limits.slow_read_bytes_per_month,
        read_bytes_month: read_bytes,
        stored,
        early_delete,
        estimate,
        pricing: slow_tier::PRICING,
        month_start,
        month_end,
    })
}
