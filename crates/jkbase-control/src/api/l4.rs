//! L4 (UDP/TCP) ingress: per-project egress limits, public-port listing and pinning.

use super::*;

/// `GET /projects/{id}/l4/limits` — the project's L4 egress override, or `{}` when it has none.
/// Owner-readable (a tenant may see what it has been granted); ADMIN-ONLY to write.
pub(super) async fn get_project_l4_limits(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let is_admin = state.is_admin_request(&headers);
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
    match state.store.get_l4_egress_limits(&id) {
        Ok(limits) => Json(limits.unwrap_or_default()).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// `DELETE /projects/{id}/l4/limits` — PLATFORM-ADMIN revoke of a project's L4 egress override,
/// returning it to the platform defaults.
///
/// Needed because every field of the override is `Option` with "absent = leave alone", so `POST`
/// can raise or change a grant but can never UNSET one — without this a grant was permanent for
/// the lifetime of the project id, and the only way back to defaults was deleting the project.
/// Revoking a grant is the action an operator most needs to be able to take quickly.
pub(super) async fn clear_project_l4_limits(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !state.is_admin_request(&headers) {
        // 404, not 403 — same reasoning as the setter: reveal nothing about which projects exist.
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("project '{id}' not found"),
            }),
        )
            .into_response();
    }
    match state.store.remove_l4_egress_limits(&id) {
        Ok(existed) => {
            if existed {
                info!(project = %id, "l4 egress override revoked (back to platform defaults)");
            }
            // Takes effect on any live port within a reconcile tick, like a POST.
            Json(serde_json::json!({ "cleared": existed })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: format!("could not clear L4 limits: {e}"),
            }),
        )
            .into_response(),
    }
}

/// `POST /projects/{id}/l4/limits` — PLATFORM-ADMIN set of a project's L4 egress limits.
///
/// Admin-only with no owner-scoped path at all, unlike the quota routes: these numbers govern how
/// much a project may REPLY, so a tenant able to write its own would write infinity. Raising them
/// still cannot widen what a third party receives — every reply passes the platform victim
/// backstop afterwards (see `L4EgressLimits`).
///
/// Takes effect on a RUNNING port within one reconcile tick — the loop re-resolves each live
/// port's limits every pass and pushes any change into the pump. Not instant, deliberately: the
/// alternative is a control-store read on the per-datagram path.
///
/// A LOWERED limit binds from the next token refill rather than clawing back tokens already
/// granted, so at most one burst of over-send survives a tightening. For an immediate stop the
/// lever is still port teardown + quarantine (L4 design §8), not this endpoint.
pub(super) async fn set_project_l4_limits(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<jkbase_control_l4_limits_req::SetL4LimitsRequest>,
) -> impl IntoResponse {
    if !state.is_admin_request(&headers) {
        // 404 rather than 403: an unauthenticated caller learns nothing about which projects exist.
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("project '{id}' not found"),
            }),
        )
            .into_response();
    }
    if state.store.get_project(&id).ok().flatten().is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("project '{id}' not found"),
            }),
        )
            .into_response();
    }
    // An empty body would write a row that changes nothing and report success; reject it so a
    // mistyped field surfaces instead of silently doing nothing.
    if req.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "no L4 limit fields provided".into(),
            }),
        )
            .into_response();
    }
    // Reject values that would silently blackhole the project. The resolve path is careful that an
    // OMITTED field falls back to the platform default — but an explicitly supplied `0` sailed
    // straight through to `TokenBucket::new(0.0, 0.0, _)`, which admits nothing. The tenant would
    // see total packet loss and every counter would read "the platform refused it", i.e. the
    // config mistake would present as a pump fault. A burst below one MTU-sized datagram is the
    // same bug in slower motion: the bucket can never accumulate enough for a full packet.
    const MIN_BURST_BYTES: u64 = 1500;
    const MAX_BPS: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB/s — a typo guard, not a policy bound.
    let mut bad: Vec<String> = Vec::new();
    for (name, v) in [
        ("per_source_bps", req.per_source_bps),
        ("per_project_bps", req.per_project_bps),
    ] {
        match v {
            Some(0) => bad.push(format!("{name} must be > 0 (0 admits nothing)")),
            Some(x) if x > MAX_BPS => bad.push(format!("{name} exceeds {MAX_BPS} bytes/sec")),
            _ => {}
        }
    }
    if let Some(b) = req.per_source_burst {
        if b < MIN_BURST_BYTES {
            bad.push(format!(
                "per_source_burst must be >= {MIN_BURST_BYTES} (a burst below one datagram never admits a full packet)"
            ));
        } else if b > MAX_BPS {
            bad.push(format!("per_source_burst exceeds {MAX_BPS} bytes"));
        }
    }
    if !bad.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: bad.join("; "),
            }),
        )
            .into_response();
    }
    // Merge onto the CURRENT override so a partial set preserves fields it didn't mention. A
    // field left unset stays unset, and the platform default applies to it at resolve time.
    //
    // FAIL CLOSED on a read error rather than merging onto an empty override: swallowing it would
    // silently REVOKE previously granted fields while reporting success, which is the same class
    // of bug as a silent grant. Mirrors `set_project_quota`.
    let mut limits = match state.store.get_l4_egress_limits(&id) {
        Ok(existing) => existing.unwrap_or_default(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: format!("could not read existing L4 limits: {e}"),
                }),
            )
                .into_response();
        }
    };
    if let Some(v) = req.per_source_bps {
        limits.per_source_bps = Some(v);
    }
    if let Some(v) = req.per_source_burst {
        limits.per_source_burst = Some(v);
    }
    if let Some(v) = req.per_project_bps {
        limits.per_project_bps = Some(v);
    }
    match state.store.set_l4_egress_limits(&id, &limits) {
        Ok(()) => Json(limits).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// Request body for [`set_project_l4_limits`]. Separate from the stored type so an absent field
/// means "leave alone" rather than "clear".
mod jkbase_control_l4_limits_req {
    use serde::Deserialize;

    #[derive(Deserialize)]
    pub struct SetL4LimitsRequest {
        #[serde(default)]
        pub per_source_bps: Option<u64>,
        #[serde(default)]
        pub per_source_burst: Option<u64>,
        #[serde(default)]
        pub per_project_bps: Option<u64>,
    }

    impl SetL4LimitsRequest {
        pub fn is_empty(&self) -> bool {
            self.per_source_bps.is_none()
                && self.per_source_burst.is_none()
                && self.per_project_bps.is_none()
        }
    }
}

#[derive(Serialize)]
struct L4PortResponse {
    name: String,
    proto: String,
    external_port: u16,
    guest_port: u16,
    pinned: bool,
}

/// `GET /projects/{id}/l4` — owner-scoped list of the project's allocated L4 ports. This is
/// how a non-pinned tenant discovers its random `external_port`. See
/// docs/managed-l4-udp-ingress-design.md.
pub(super) async fn list_l4_ports(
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
    match state.store.list_port_allocations_for_project(&id) {
        Ok(mut ports) => {
            ports.sort_by(|a, b| a.name.cmp(&b.name));
            let out: Vec<L4PortResponse> = ports
                .into_iter()
                .map(|p| L4PortResponse {
                    name: p.name,
                    proto: p.proto,
                    external_port: p.external_port,
                    guest_port: p.guest_port,
                    pinned: p.pinned,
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

#[derive(Deserialize)]
pub(super) struct PinL4Request {
    name: String,
    port: u16,
}

/// Why a pin was refused — the handler maps each to a distinct HTTP status.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum L4PinError {
    /// Port 0 or a reserved platform port (80/443).
    ReservedPort(u16),
    /// The port is already held by another `(project, name)` — pins never evict incumbents.
    Conflict(u16),
}

/// Pure decision core for a pin: validate the port + compute the allocation to save and any
/// prior port to quarantine. Admin-gating and project-existence are the handler's job; this
/// is the port logic, unit-tested. Preserves a post-deploy row's tenant fields (proto/
/// guest_port/transit) via struct-update; a pre-deploy pin creates a placeholder the next
/// deploy fills.
pub(super) fn plan_l4_pin(
    existing: Option<&PortAllocation>,
    all: &[PortAllocation],
    project_id: &str,
    name: &str,
    port: u16,
) -> Result<(PortAllocation, Option<u16>), L4PinError> {
    if port == 0 || port == 80 || port == 443 {
        return Err(L4PinError::ReservedPort(port));
    }
    // Never evict an incumbent: reject a port held by any OTHER (project, name).
    if all
        .iter()
        .any(|a| a.external_port == port && !(a.project_id == project_id && a.name == name))
    {
        return Err(L4PinError::Conflict(port));
    }
    let alloc = match existing {
        Some(cur) => PortAllocation {
            external_port: port,
            pinned: true,
            ..cur.clone()
        },
        None => PortAllocation {
            project_id: project_id.to_string(),
            name: name.to_string(),
            proto: "udp".to_string(),
            external_port: port,
            guest_port: 0,
            agent_udp_port: 0,
            pinned: true,
            host_id: String::new(),
            placement_epoch: 0,
        },
    };
    // Quarantine a MOVED port's prior value so a stale client can't hit the reused port.
    let quarantine = existing
        .filter(|cur| cur.external_port != port)
        .map(|cur| cur.external_port);
    Ok((alloc, quarantine))
}

/// `POST /projects/{id}/l4` — PLATFORM-ADMIN pin of a fixed external port for a project's
/// `[l4.<name>]` (e.g. TeamSpeak's 9987). Requires a valid `X-Admin-Token`; a tenant can
/// never self-pin a well-known port. Writes `pinned=true` + the fixed `external_port` to the
/// allocation, which the deploy path sticky-reuses (filling proto/guest_port/transit at the
/// next deploy). Never evicts an incumbent: a port already held by ANOTHER (project,name) is
/// rejected. A moved port's prior value is quarantined. See §3(b).
pub(super) async fn pin_l4_port(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<PinL4Request>,
) -> impl IntoResponse {
    if !state.is_admin_request(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "pinning an L4 port requires a platform-admin token (X-Admin-Token)".into(),
            }),
        )
            .into_response();
    }
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "`name` (the [l4.<name>] key) is required".into(),
            }),
        )
            .into_response();
    }
    // The project must exist (a pin may precede the stanza's first deploy, so no allocation
    // need exist yet — but the project must).
    if !matches!(state.store.get_project(&id), Ok(Some(_))) {
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("project '{id}' not found"),
            }),
        )
            .into_response();
    }
    let all = match state.store.list_port_allocations() {
        Ok(a) => a,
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
    let existing = state.store.get_port_allocation(&id, &name).ok().flatten();
    let (alloc, quarantine) = match plan_l4_pin(existing.as_ref(), &all, &id, &name, req.port) {
        Ok(x) => x,
        Err(L4PinError::ReservedPort(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: "port must be non-zero and not a reserved platform port (80/443)".into(),
                }),
            )
                .into_response();
        }
        Err(L4PinError::Conflict(p)) => {
            return (
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    error: format!("port {p} is already allocated to another project"),
                }),
            )
                .into_response();
        }
    };
    if let Some(old) = quarantine {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = state.store.quarantine_port(old, now);
    }
    if let Err(e) = state.store.save_port_allocation(&alloc) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response();
    }
    Json(serde_json::json!({
        "name": alloc.name,
        "external_port": alloc.external_port,
        "pinned": alloc.pinned,
    }))
    .into_response()
}
