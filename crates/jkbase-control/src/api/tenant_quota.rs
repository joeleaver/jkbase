//! Per-tenant limits: how many projects it may have, and what its managed-DB relays may hold warm.

use super::*;
use crate::store::TenantQuotaLimits;

#[derive(Serialize)]
pub struct TenantQuotaResponse {
    /// Max projects the tenant may hold warm simultaneously via managed-DB relays.
    pub warm_vm_max: u32,
    /// Max TOTAL live managed-DB relays the tenant may hold across all its projects.
    pub warm_relay_max: u32,
    /// Max projects the tenant may have when it creates another.
    pub projects_max: u32,
    /// How many it has, those still being deleted included.
    pub projects: usize,
    /// Of those, the ones still being deleted.
    pub projects_deleting: usize,
    /// True if this tenant has an override (vs the platform default).
    pub overridden: bool,
}

/// A partial update, as a project's quota takes: an omitted limit keeps its current value, and a
/// misspelled one is refused rather than ignored.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SetTenantQuotaRequest {
    pub warm_vm_max: Option<u32>,
    pub warm_relay_max: Option<u32>,
    /// Platform operator only, up or down.
    pub projects_max: Option<u32>,
}

impl SetTenantQuotaRequest {
    fn is_empty(&self) -> bool {
        self.warm_vm_max.is_none() && self.warm_relay_max.is_none() && self.projects_max.is_none()
    }

    /// `current` with what the request sets. An admin may set any value (incl. 0 to disable). A
    /// tenant can only lower its warm limits: each is clamped to its CURRENT value (default or an
    /// admin's grant), so that saving the current value again doesn't claw a grant back, and to at
    /// least 1, so that it can't lock itself out of the DB reach plane.
    fn onto(&self, current: TenantQuotaLimits, is_admin: bool) -> TenantQuotaLimits {
        let warm = |asked: Option<u32>, current: u32| match asked {
            None => current,
            Some(v) if is_admin => v,
            Some(v) => v.min(current).max(1),
        };
        TenantQuotaLimits {
            warm_vm_max: warm(self.warm_vm_max, current.warm_vm_max),
            warm_relay_max: warm(self.warm_relay_max, current.warm_relay_max),
            projects_max: match self.projects_max {
                Some(v) if is_admin => v,
                _ => current.projects_max,
            },
        }
    }
}

/// Whether the caller may see and set `tenant_id`'s limits: its own, or for a platform admin any
/// that exists.
fn permitted(
    state: &AppState,
    caller: &Tenant,
    tenant_id: &str,
    is_admin: bool,
) -> Option<Response> {
    let known = if is_admin {
        match state.store.get_tenant(tenant_id) {
            Ok(t) => t.is_some(),
            Err(e) => return Some(internal_error(e)),
        }
    } else {
        tenant_id == caller.id
    };
    let error = format!("tenant '{tenant_id}' not found");
    (!known).then(|| (StatusCode::NOT_FOUND, Json(ErrorResponse { error })).into_response())
}

fn respond(state: &AppState, tenant_id: &str) -> Response {
    let read = || {
        let limits = state.store.get_tenant_quota(tenant_id)?;
        let used = state.store.project_use(tenant_id)?;
        anyhow::Ok(TenantQuotaResponse {
            warm_vm_max: limits.warm_vm_max,
            warm_relay_max: limits.warm_relay_max,
            projects_max: limits.projects_max,
            projects: used.count,
            projects_deleting: used.deleting,
            overridden: state.store.get_tenant_quota_override(tenant_id)?.is_some(),
        })
    };
    match read() {
        Ok(quota) => Json(quota).into_response(),
        Err(e) => internal_error(e),
    }
}

/// `GET /tenants/{tenant_id}/quota`
pub(super) async fn get_tenant_quota(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(tenant_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let is_admin = state.is_admin_request(&headers);
    permitted(&state, &tenant, &tenant_id, is_admin).unwrap_or_else(|| respond(&state, &tenant_id))
}

/// `POST /tenants/{tenant_id}/quota`: set the limits the request names. A platform operator
/// presenting a valid `X-Admin-Token` may set them for any tenant, to any value; a tenant may only
/// lower its own warm limits (untrusted-tenant threat model). No admin token configured ⇒ nobody is
/// one.
pub(super) async fn set_tenant_quota(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(tenant_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<SetTenantQuotaRequest>,
) -> Response {
    let is_admin = state.is_admin_request(&headers);
    if let Some(refusal) = permitted(&state, &tenant, &tenant_id, is_admin) {
        return refusal;
    }
    if req.is_empty() {
        return bad_request("no quota fields provided");
    }
    if req.projects_max.is_some() && !is_admin {
        let error = "projects_max can only be set by the platform operator".to_string();
        return (StatusCode::FORBIDDEN, Json(ErrorResponse { error })).into_response();
    }
    let changed = state
        .store
        .update_tenant_quota(&tenant_id, |current| req.onto(current, is_admin));
    match changed {
        Ok(limits) => {
            if req.projects_max.is_some() {
                info!(tenant_id = %tenant_id, projects_max = limits.projects_max, "project limit set");
            }
            respond(&state, &tenant_id)
        }
        Err(e) => internal_error(e),
    }
}
