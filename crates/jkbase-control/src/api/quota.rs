//! Usage and quotas: per-project limits (incl. the admin-only build limits) and
//! per-tenant limits.

use super::*;
use crate::store::MonthToDate;
use jkbase_common::vm_role::{VmRole, vm_id};

#[derive(Serialize)]
pub struct UsageResponse {
    /// Month-to-date CPU seconds (cpu_jiffies / USER_HZ).
    pub cpu_seconds: f64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// Latest billed storage sample (data disks by blocks actually in use).
    pub storage_bytes: u64,
    /// What the storage quota CHECKS count right now: as `storage_bytes` but with each data disk
    /// at its full size (`jkbase_common::storage::project_reserved_bytes`). This, not the billed
    /// figure, is what a deploy / object write is refused against. `#[serde(default)]` on the
    /// wire for older clients.
    #[serde(default)]
    pub storage_reserved_bytes: u64,
    /// Month-to-date server-side build-VM seconds.
    pub build_seconds: u64,
    /// Month-to-date DB-attributable warm-VM seconds (time a VM was held warm by a
    /// managed-DB reach-plane relay). `#[serde(default)]` on the wire for older clients.
    #[serde(default)]
    pub warm_seconds: u64,
    /// Month-to-date managed-mail recipients accepted by the provider.
    #[serde(default)]
    pub mail_sent: u64,
    /// Month-to-date managed-mail bytes handed to the provider (also counted as bandwidth).
    #[serde(default)]
    pub mail_bytes: u64,
    /// Month-to-date inbound recipients accepted (M4).
    #[serde(default)]
    pub mail_received: u64,
    /// Month-to-date inbound bytes (size × recipients; the TAP meter bills the delivery).
    #[serde(default)]
    pub mail_received_bytes: u64,
    /// Month-to-date slow-tier bytes fetched from the provider (what `slow_read_bytes_per_month`
    /// caps).
    #[serde(default)]
    pub slow_read_bytes: u64,
    /// This month's early-deleted slow bytes of this project (deleted before their 30-day
    /// minimum, so still billed and still counted against the owner's slow cap until it runs out).
    #[serde(default)]
    pub slow_early_delete_bytes: u64,
    /// Slow-tier bytes now: local vs moved vs pending, and the owner's budget. Absent when this
    /// process has no object-store service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow: Option<SlowUsage>,
    pub month_start: u64,
}

#[derive(Serialize)]
pub struct QuotaResponse {
    pub storage_bytes_max: u64,
    pub bandwidth_bytes_per_month: u64,
    pub build_seconds_per_month: u64,
    pub max_objects: u64,
    pub max_buckets: u64,
    /// Build-VM guest RAM override in MiB; `null` = the host's default build size.
    pub build_mem_mib: Option<u32>,
    /// Build-VM wall-clock cap override in seconds; `null` = the host's default.
    pub build_timeout_secs: Option<u32>,
    /// Build-VM vCPU override; `null` = the host's default.
    pub build_vcpus: Option<u32>,
    /// Managed mail: daily send ceiling (recipients); warm-up climbs to it.
    pub mail_sent_per_day: u64,
    /// Managed mail: bytes that may sit in the edge's spool for this project at once.
    pub mail_queued_bytes_max: u64,
    /// Managed mail: inbound recipients accepted per UTC day.
    pub mail_received_per_day: u64,
    /// Slow storage tier: bytes the project may hold there; `0` = slow tier off.
    pub slow_storage_bytes_max: u64,
    /// Slow storage tier: provider bytes the project may read per UTC month.
    pub slow_read_bytes_per_month: u64,
    /// Slow storage tier now, incl. the owner's in-force bytes and cap (what a slow upload is
    /// refused against). Absent when this process has no object-store service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slow: Option<SlowUsage>,
    /// True if this project has a per-project override (vs platform defaults).
    pub overridden: bool,
    pub bandwidth_blocked: bool,
    pub blocked_reason: Option<String>,
}

/// A partial quota update. EVERY cap is optional: an omitted field (`None`) keeps the
/// project's CURRENT effective value rather than resetting it. This makes a partial set
/// safe from ANY client — load-bearing under `--admin-token`, where the clamp is skipped
/// and a spurious `0` would silently zero an untouched cap (the prod footgun that zeroed
/// `oxidegen`'s storage cap while only raising its bandwidth, 2026-07-02).
///
/// `deny_unknown_fields` rejects a misspelled cap (e.g. `storage_gib`) instead of
/// silently dropping it — without required fields there is otherwise nothing to force a
/// 422 on a typo'd body.
impl QuotaResponse {
    fn new(
        limits: &crate::store::QuotaLimits,
        overridden: bool,
        status: Option<crate::store::QuotaStatus>,
    ) -> Self {
        Self {
            storage_bytes_max: limits.storage_bytes_max,
            bandwidth_bytes_per_month: limits.bandwidth_bytes_per_month,
            build_seconds_per_month: limits.build_seconds_per_month,
            max_objects: limits.max_objects,
            max_buckets: limits.max_buckets,
            build_mem_mib: limits.build_mem_mib,
            build_timeout_secs: limits.build_timeout_secs,
            build_vcpus: limits.build_vcpus,
            mail_sent_per_day: limits.mail_sent_per_day,
            mail_queued_bytes_max: limits.mail_queued_bytes_max,
            mail_received_per_day: limits.mail_received_per_day,
            slow_storage_bytes_max: limits.slow_storage_bytes_max,
            slow_read_bytes_per_month: limits.slow_read_bytes_per_month,
            slow: None,
            overridden,
            bandwidth_blocked: status.as_ref().is_some_and(|s| s.bandwidth_blocked),
            blocked_reason: status.and_then(|s| s.blocked_reason),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SetQuotaRequest {
    #[serde(default)]
    pub storage_bytes_max: Option<u64>,
    #[serde(default)]
    pub bandwidth_bytes_per_month: Option<u64>,
    #[serde(default)]
    pub build_seconds_per_month: Option<u64>,
    #[serde(default)]
    pub max_objects: Option<u64>,
    #[serde(default)]
    pub max_buckets: Option<u64>,
    /// Build-VM guest RAM in MiB, platform-admin only (see [`check_build_limits`]). `0`
    /// clears the override back to the host default; any other value must lie within
    /// `BUILD_MEM_MIB_MIN..=BUILD_MEM_MIB_MAX`.
    #[serde(default)]
    pub build_mem_mib: Option<u32>,
    /// Build-VM wall-clock cap in seconds; admin-only, `0` clears, else
    /// `BUILD_TIMEOUT_SECS_MIN..=BUILD_TIMEOUT_SECS_MAX`.
    #[serde(default)]
    pub build_timeout_secs: Option<u32>,
    /// Build-VM vCPUs; admin-only, `0` clears, else `BUILD_VCPUS_MIN..=BUILD_VCPUS_MAX`.
    #[serde(default)]
    pub build_vcpus: Option<u32>,
    /// Managed-mail daily ceiling (recipients). Clamped for tenants like the other caps, so only
    /// an admin raises it past what the project already has.
    #[serde(default)]
    pub mail_sent_per_day: Option<u64>,
    #[serde(default)]
    pub mail_queued_bytes_max: Option<u64>,
    #[serde(default)]
    pub mail_received_per_day: Option<u64>,
    /// Slow-tier bytes the project may hold; platform-admin only (see [`check_slow_limits`]).
    /// `0` turns the slow tier off for the project.
    #[serde(default)]
    pub slow_storage_bytes_max: Option<u64>,
    /// Slow-tier provider read bytes per month; platform-admin only.
    #[serde(default)]
    pub slow_read_bytes_per_month: Option<u64>,
}

impl SetQuotaRequest {
    /// True if no cap was supplied at all. Such a body would merge to a pure no-op yet
    /// still persist an override row (flipping `overridden` true) and return 200 — a
    /// silent-success footgun, so callers reject it rather than write it.
    pub(super) fn is_empty(&self) -> bool {
        self.storage_bytes_max.is_none()
            && self.bandwidth_bytes_per_month.is_none()
            && self.build_seconds_per_month.is_none()
            && self.max_objects.is_none()
            && self.max_buckets.is_none()
            && self.build_mem_mib.is_none()
            && self.build_timeout_secs.is_none()
            && self.build_vcpus.is_none()
            && self.mail_sent_per_day.is_none()
            && self.mail_queued_bytes_max.is_none()
            && self.mail_received_per_day.is_none()
            && self.slow_storage_bytes_max.is_none()
            && self.slow_read_bytes_per_month.is_none()
    }
}

/// Gate the admin-only build-VM fields of a quota write (memory, timeout, vCPUs). Unlike the
/// other caps they are never "clamped to default" for a tenant: the default is the host's,
/// and a bigger or longer build VM spends RAM, CPU and admission time shared by every
/// tenant, so only a platform admin may touch them at all (a tenant body carrying any of
/// them is refused outright rather than silently dropped, so the CLI can't report a success
/// that didn't happen). The range checks are typo guards; the host also refuses a memory
/// size above its build-memory budget when the build runs.
pub(super) fn check_build_limits(
    req: &SetQuotaRequest,
    is_admin: bool,
) -> Result<(), (StatusCode, String)> {
    use crate::store::{
        BUILD_MEM_MIB_MAX, BUILD_MEM_MIB_MIN, BUILD_TIMEOUT_SECS_MAX, BUILD_TIMEOUT_SECS_MIN,
        BUILD_VCPUS_MAX, BUILD_VCPUS_MIN,
    };
    let fields = [
        ("build_mem_mib", req.build_mem_mib, BUILD_MEM_MIB_MIN, BUILD_MEM_MIB_MAX),
        (
            "build_timeout_secs",
            req.build_timeout_secs,
            BUILD_TIMEOUT_SECS_MIN,
            BUILD_TIMEOUT_SECS_MAX,
        ),
        ("build_vcpus", req.build_vcpus, BUILD_VCPUS_MIN, BUILD_VCPUS_MAX),
    ];
    for (name, value, min, max) in fields {
        match value {
            None => {}
            Some(_) if !is_admin => {
                return Err((
                    StatusCode::FORBIDDEN,
                    format!("{name} can only be set by the platform operator"),
                ));
            }
            Some(0) => {}
            Some(v) if (min..=max).contains(&v) => {}
            Some(v) => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("{name} {v} is out of range ({min}..={max}, or 0 to clear)"),
                ));
            }
        }
    }
    Ok(())
}

/// Gate the admin-only slow-tier fields of a quota write. Like the build-VM limits they are
/// refused outright for a tenant, not clamped: slow bytes are paid to a provider, the tier is off
/// (`0`) until the operator grants it, and an owner able to lower it to 0 and raise it again
/// would reset nothing it shouldn't — but an owner able to raise it at all would spend our
/// provider bill. Any value is valid for the admin (`0` = off).
pub(super) fn check_slow_limits(
    req: &SetQuotaRequest,
    is_admin: bool,
) -> Result<(), (StatusCode, String)> {
    let fields = [
        ("slow_storage_bytes_max", req.slow_storage_bytes_max),
        ("slow_read_bytes_per_month", req.slow_read_bytes_per_month),
    ];
    for (name, value) in fields {
        if value.is_some() && !is_admin {
            return Err((
                StatusCode::FORBIDDEN,
                format!("{name} can only be set by the platform operator"),
            ));
        }
    }
    Ok(())
}

/// Merge a partial [`SetQuotaRequest`] onto the project's CURRENT effective limits.
/// An omitted cap keeps `current` (never resets to 0). A present cap is clamped for
/// tenants to the higher of the platform default and the cap's current value: a tenant
/// can never take a cap above what it already has (it only exceeds the default where an
/// admin granted it), and asking for more never LOWERS an admin grant. Clamping to the
/// default alone did exactly that: plotweb's 400-minute grant became 200 when its owner
/// asked for more after hitting the cap (2026-12-12..14). A platform-admin write
/// (`is_admin`) may set any value. Pure so the merge/clamp is unit-testable without an
/// `AppState`.
pub(super) fn resolve_quota(
    req: &SetQuotaRequest,
    current: &crate::store::QuotaLimits,
    is_admin: bool,
) -> crate::store::QuotaLimits {
    let field = |requested: Option<u64>, current: u64, default: u64| match requested {
        None => current,
        Some(v) if is_admin => v,
        Some(v) => v.min(default.max(current)),
    };
    let d = crate::store::DEFAULT_QUOTA;
    crate::store::QuotaLimits {
        storage_bytes_max: field(
            req.storage_bytes_max,
            current.storage_bytes_max,
            d.storage_bytes_max,
        ),
        bandwidth_bytes_per_month: field(
            req.bandwidth_bytes_per_month,
            current.bandwidth_bytes_per_month,
            d.bandwidth_bytes_per_month,
        ),
        build_seconds_per_month: field(
            req.build_seconds_per_month,
            current.build_seconds_per_month,
            d.build_seconds_per_month,
        ),
        max_objects: field(req.max_objects, current.max_objects, d.max_objects),
        max_buckets: field(req.max_buckets, current.max_buckets, d.max_buckets),
        // Admin-gated by `check_build_limits` before this runs; `0` clears an override.
        build_mem_mib: build_override(req.build_mem_mib, current.build_mem_mib),
        build_timeout_secs: build_override(req.build_timeout_secs, current.build_timeout_secs),
        build_vcpus: build_override(req.build_vcpus, current.build_vcpus),
        mail_sent_per_day: field(req.mail_sent_per_day, current.mail_sent_per_day, d.mail_sent_per_day),
        mail_queued_bytes_max: field(
            req.mail_queued_bytes_max,
            current.mail_queued_bytes_max,
            d.mail_queued_bytes_max,
        ),
        mail_received_per_day: field(
            req.mail_received_per_day,
            current.mail_received_per_day,
            d.mail_received_per_day,
        ),
        // Admin-gated by `check_slow_limits` before this runs: taken as given.
        slow_storage_bytes_max: req
            .slow_storage_bytes_max
            .unwrap_or(current.slow_storage_bytes_max),
        slow_read_bytes_per_month: req
            .slow_read_bytes_per_month
            .unwrap_or(current.slow_read_bytes_per_month),
    }
}

/// Merge one admin-only build-VM override: omitted keeps `current`, `0` clears to the host
/// default, anything else (already range-checked) replaces it.
fn build_override(requested: Option<u32>, current: Option<u32>) -> Option<u32> {
    match requested {
        None => current,
        Some(0) => None,
        Some(v) => Some(v),
    }
}

#[derive(Serialize)]
pub struct TenantQuotaResponse {
    /// Max projects the tenant may hold warm simultaneously via managed-DB relays.
    pub warm_vm_max: u32,
    /// Max TOTAL live managed-DB relays the tenant may hold across all its projects.
    pub warm_relay_max: u32,
    /// True if this tenant has an override (vs the platform default).
    pub overridden: bool,
}

#[derive(Deserialize)]
pub struct SetTenantQuotaRequest {
    pub warm_vm_max: u32,
    pub warm_relay_max: u32,
}

/// Month-to-date metered usage for a project. Works while hibernated (store-only).
pub(super) async fn get_project_usage(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let project = match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => p,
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
    let now = auth::timestamp();
    let month_start = crate::store::month_start_epoch(now);
    let base = match state.store.sum_month_to_date(&id, month_start) {
        Ok(mtd) => mtd,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: e.to_string(),
                }),
            )
                .into_response();
        }
    };
    // Roll up the usage of the project's other VMs, if any (P2, decision #3): a dedicated DB runs in
    // a sibling VM metered under `{id}.db`; a co-located or DB-less project has no such rows so this
    // adds zero. The suffix can never collide with a real project id (`is_valid_project_id` forbids
    // `.`); the `sum_month_to_date` `"{id}:"` prefix excludes `"{id}.db:"`, so the two never
    // double-count. Storage is NOT rolled up: a sibling's disk is billed on the base row
    // (`project_storage_bytes`, which the quota caps enforce), and a `.db` row's gauge may still
    // hold a pre-move sample this month.
    let siblings: Vec<_> = VmRole::ALL
        .iter()
        .filter(|role| role.has_own_usage_row())
        .map(|role| {
            let row = vm_id(&id, *role);
            let sum = state.store.sum_month_to_date(&row, month_start);
            sum.unwrap_or_default()
        })
        .collect();
    let with_siblings = |of: fn(&MonthToDate) -> u64| {
        siblings
            .iter()
            .fold(of(&base), |sum, row| sum.saturating_add(of(row)))
    };
    let storage_reserved_bytes = {
        let data_dir = state
            .deploy_dir
            .parent()
            .unwrap_or(&state.deploy_dir)
            .to_path_buf();
        let pid = id.clone();
        tokio::task::spawn_blocking(move || {
            jkbase_common::storage::project_reserved_bytes(&data_dir, &pid)
        })
        .await
        .unwrap_or(0)
    };
    Json(UsageResponse {
        cpu_seconds: with_siblings(|r| r.cpu_jiffies) as f64 / 100.0,
        rx_bytes: with_siblings(|r| r.rx_bytes),
        tx_bytes: with_siblings(|r| r.tx_bytes),
        storage_bytes: base.storage_bytes,
        storage_reserved_bytes,
        build_seconds: with_siblings(|r| r.build_seconds),
        warm_seconds: with_siblings(|r| r.warm_seconds),
        mail_sent: base.mail_sent,
        mail_bytes: base.mail_bytes,
        mail_received: base.mail_received,
        mail_received_bytes: base.mail_received_bytes,
        slow_read_bytes: base.slow_read_bytes,
        slow_early_delete_bytes: state
            .store
            .project_early_delete_bytes_month(
                crate::store::LedgerOwner::of(project.tenant_id.as_deref(), &id),
                &id,
                now,
            )
            .unwrap_or_default(),
        slow: slow_usage(&state, &id).await,
        month_start,
    })
    .into_response()
}

pub(super) async fn get_project_quota(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    // Owner-scoped for tenants; a platform admin may read any project's quota (so the
    // CLI's post-`set` confirmation read shows the real values instead of a 404→default
    // when an operator sets a quota on a tenant's project via `--admin-token`).
    let is_admin = state.is_admin_request(&headers);
    match state.store.get_project(&id) {
        Ok(Some(p)) if is_admin || p.tenant_id.as_deref() == Some(&tenant.id) => {}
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
    let limits = state
        .store
        .get_quota(&id)
        .unwrap_or(crate::store::DEFAULT_QUOTA);
    let overridden = state.store.get_quota_override(&id).ok().flatten().is_some();
    let status = state.store.get_quota_status(&id).ok().flatten();
    let mut resp = QuotaResponse::new(&limits, overridden, status);
    resp.slow = slow_usage(&state, &id).await;
    Json(resp).into_response()
}

/// The object-store service's slow figures for `id`; `None` without a service or on its error
/// (logged): a display, never a check.
async fn slow_usage(state: &AppState, id: &str) -> Option<SlowUsage> {
    let os = state.objectstore.as_ref()?;
    match os.slow_usage(id).await {
        Ok(u) => Some(u),
        Err(e) => {
            tracing::warn!(project_id = %id, error = %e, "slow-tier usage unavailable");
            None
        }
    }
}

/// Set a per-project quota override by merging a PARTIAL request onto the project's
/// current effective limits. Owner-scoped. A cap the request actually carries is CLAMPED
/// for tenants to the higher of [`DEFAULT_QUOTA`] and its current value — a tenant can
/// never raise a cap above the default or an admin grant (untrusted-tenant threat model),
/// nor lose a grant by asking for more (see [`resolve_quota`]); a cap it omits is left at
/// its current value. A platform operator presenting a valid `X-Admin-Token` (server
/// `--admin-token`) bypasses both the owner-scoping and the clamp, so it can grant a
/// higher limit. No admin token configured ⇒ no admin path: every set is clamped. A body
/// carrying no cap at all is rejected (400) rather than written as a no-op override.
pub(super) async fn set_project_quota(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<SetQuotaRequest>,
) -> impl IntoResponse {
    let is_admin = state.is_admin_request(&headers);
    // Owner-scoped for tenants; a platform admin may target any project.
    let permitted = match state.store.get_project(&id) {
        Ok(Some(p)) => is_admin || p.tenant_id.as_deref() == Some(&tenant.id),
        _ => false,
    };
    if !permitted {
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("project '{id}' not found"),
            }),
        )
            .into_response();
    }
    // A request that sets nothing is a no-op that would still write an override row and
    // report success — reject it so a mistyped/empty body surfaces as an error.
    if req.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "no quota fields provided".into(),
            }),
        )
            .into_response();
    }
    // Merge the partial request onto the project's CURRENT effective limits: an omitted
    // cap is preserved (NOT zeroed), a present cap is clamped for tenants (see
    // `resolve_quota`) and
    // may be raised above it by an admin. Reading `current` here (not on the client) is
    // what makes a partial admin set safe cross-tenant — the CLI's own GET is owner-scoped
    // and would 404→0 for a project the admin doesn't own. FAIL CLOSED on a store read
    // error: never merge onto DEFAULT_QUOTA, which would silently claw back an
    // above-default admin grant on the caps this request leaves untouched.
    let current = match state.store.get_quota(&id) {
        Ok(limits) => limits,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: format!("failed to read current quota: {e}"),
                }),
            )
                .into_response();
        }
    };
    if let Err((status, error)) =
        check_build_limits(&req, is_admin).and_then(|()| check_slow_limits(&req, is_admin))
    {
        return (status, Json(ErrorResponse { error })).into_response();
    }
    let limits = resolve_quota(&req, &current, is_admin);
    match state.store.set_quota(&id, &limits) {
        // A fresh write: reported unblocked, as before (enforcement re-evaluates on its loop).
        Ok(()) => Json(QuotaResponse::new(&limits, true, None)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

pub(super) async fn get_tenant_quota(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(tenant_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    // A tenant may read only its OWN quota; a platform admin may read any tenant's.
    if !state.is_admin_request(&headers) && tenant_id != tenant.id {
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("tenant '{tenant_id}' not found"),
            }),
        )
            .into_response();
    }
    let limits = state
        .store
        .get_tenant_quota(&tenant_id)
        .unwrap_or(crate::store::DEFAULT_TENANT_QUOTA);
    let overridden = state
        .store
        .get_tenant_quota_override(&tenant_id)
        .ok()
        .flatten()
        .is_some();
    Json(TenantQuotaResponse {
        warm_vm_max: limits.warm_vm_max,
        warm_relay_max: limits.warm_relay_max,
        overridden,
    })
    .into_response()
}

/// Set a per-tenant quota override. Owner-scoped and CLAMPED to the platform default
/// for tenants: a tenant can only *lower* its own warm-VM cap, never raise it above
/// [`DEFAULT_TENANT_QUOTA`] (untrusted-tenant threat model). A platform operator
/// presenting a valid `X-Admin-Token` bypasses both the scoping and the clamp, so ops
/// can grant a paying tenant a higher cap. No admin token configured ⇒ every set is
/// clamped. Mirrors [`set_project_quota`].
pub(super) async fn set_tenant_quota(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(tenant_id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<SetTenantQuotaRequest>,
) -> impl IntoResponse {
    let is_admin = state.is_admin_request(&headers);
    if !is_admin && tenant_id != tenant.id {
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("tenant '{tenant_id}' not found"),
            }),
        )
            .into_response();
    }
    // Tenants may only self-restrict; an admin may set any value (incl. 0 to disable).
    // For a non-admin we clamp EACH cap to the tenant's CURRENT effective value (default
    // or an admin-granted override) rather than the platform default, so re-saving the
    // current value doesn't silently claw back an admin grant; and we floor at 1 so a
    // tenant can't accidentally set 0 and lock itself out of the DB reach plane. Both
    // caps are required in the request (symmetric); one shared read of the current quota
    // drives both clamps.
    let current = state
        .store
        .get_tenant_quota(&tenant_id)
        .unwrap_or(crate::store::DEFAULT_TENANT_QUOTA);
    let warm_vm_max = if is_admin {
        req.warm_vm_max
    } else {
        req.warm_vm_max.min(current.warm_vm_max).max(1)
    };
    let warm_relay_max = if is_admin {
        req.warm_relay_max
    } else {
        req.warm_relay_max.min(current.warm_relay_max).max(1)
    };
    let limits = crate::store::TenantQuotaLimits {
        warm_vm_max,
        warm_relay_max,
    };
    match state.store.set_tenant_quota(&tenant_id, &limits) {
        Ok(()) => Json(TenantQuotaResponse {
            warm_vm_max: limits.warm_vm_max,
            warm_relay_max: limits.warm_relay_max,
            overridden: true,
        })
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
