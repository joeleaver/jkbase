//! Project creation, listing, lookup, deletion, status and logs.

use super::*;
use crate::store::ProjectLimitReached;

#[derive(Deserialize)]
pub struct CreateProjectRequest {
    pub name: String,
}

#[derive(Serialize)]
pub struct ProjectResponse {
    pub id: String,
    pub name: String,
    pub current_version: Option<u64>,
    pub url: Option<String>,
    pub domains: Vec<String>,
}

/// 402, as the other limits answer, with the figures beside the sentence.
fn project_limit_reached(limit: &ProjectLimitReached) -> Response {
    let body = serde_json::json!({
        "error": limit.to_string(),
        "code": "project_limit",
        "projects": limit.used.count,
        "projects_max": limit.used.max,
    });
    (StatusCode::PAYMENT_REQUIRED, Json(body)).into_response()
}

pub(super) async fn create_project(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Json(req): Json<CreateProjectRequest>,
) -> impl IntoResponse {
    let id = slug(&req.name);

    // The slug becomes a filesystem path component for per-project state (object-store
    // root, content image, data disk, hosting dir). slug() can collapse to "" (e.g.
    // ".", "/", "---") or otherwise diverge, and an empty id would resolve the
    // object-store root to the SHARED `objectstore/` parent — a cross-tenant breach.
    // Enforce the same `[a-z0-9-]` (1-63) invariant every downstream path-join assumes.
    if !is_valid_project_id(&id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!(
                    "invalid project name: must reduce to [a-z0-9-] (1-63 chars); got '{id}'"
                ),
            }),
        )
            .into_response();
    }

    if crate::store::host_is_reserved(&id) {
        return (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: format!("'{id}' is a reserved name"),
            }),
        )
            .into_response();
    }

    // Taken by a live project, or by a deleted one whose cleanup hasn't finished (tombstoned):
    // the same answer either way, so the tombstone isn't an oracle for another tenant's delete.
    match state.store.project_id_taken(&id) {
        Ok(false) => {}
        Ok(true) => return project_exists(&id),
        Err(e) => return internal_error(e),
    }

    // Before anything is claimed or purged for it. The insert below checks again, for good.
    match state.store.project_use(&tenant.id) {
        Ok(used) if used.count >= used.max as usize => {
            let tenant_id = tenant.id.clone();
            return project_limit_reached(&ProjectLimitReached { tenant_id, used });
        }
        Ok(_) => {}
        Err(e) => return internal_error(e),
    }

    // Claim the project's primary subdomain (host-key == project id). This also
    // reserves the name in the unified hostname namespace — taken BEFORE the purge below, so
    // a concurrent registration of the same id can't have its fresh state purged by ours.
    let primary = DomainRecord {
        host: id.clone(),
        project_id: id.clone(),
        tenant_id: tenant.id.clone(),
        site: None,
        kind: DomainKind::Subdomain,
        status: DomainStatus::Active,
        token: String::new(),
        created_at: auth::timestamp(),
        acme_delegation: None,
    };
    match state.store.claim_domain(&primary) {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    error: format!("'{id}' is already in use"),
                }),
            )
                .into_response();
        }
        Err(e) => return internal_error(e),
    }

    // Defense-in-depth for ids deleted before deletes were tombstoned: a crashed/interrupted
    // teardown could have left per-id state (secrets, keys, object-store root, backups, …) that
    // the deploy/auth paths would serve to the NEW owner. Purge it, fail-closed: the id is not
    // handed out unless the purge succeeded. (Per-VM artifacts — data disk, snapshots, hosting —
    // are reaped by the boot orphan sweep, which runs before the API serves.)
    if let Err(errors) = purge_control_state(&state, &id).await {
        // Roll back the claim, only while it is still ours.
        let _ = state
            .store
            .remove_domain_if_owned(&id, &primary.tenant_id, &id);
        tracing::error!(project_id = %id, errors = %errors, "pre-registration purge failed; refusing the id");
        return internal_error("could not prepare the project; try again");
    }
    // [R5] Drop any LIVE managed-DB relay for the id now that its credentials are gone.
    if let Some(cb) = &state.db_revoke_callback {
        cb(DbRevokeScope::Project(id.clone()));
    }

    let project = Project {
        id: id.clone(),
        name: req.name,
        tenant_id: Some(tenant.id),
        current_version: None,
        vm_ip: None,
        state: crate::store::ProjectState::Stopped,
        domains: Vec::new(),
        generation: None,
    };

    // Insert-only with a fresh generation, re-checking the tombstone in the same transaction
    // as the insert.
    if let Err(e) = state.store.create_project(&project) {
        // Roll back the claim — only while it is still ours (a racing remove + re-claim may
        // already have handed the name to someone else).
        let _ = state
            .store
            .remove_domain_if_owned(&id, &primary.tenant_id, &id);
        // A row (or a delete tombstone) for the slug appeared after the existence check above:
        // the same conflict as that check. The store refused without touching it, so a live
        // row keeps its own incarnation; only our claim is rolled back.
        if crate::store::is_project_exists(&e) {
            return project_exists(&id);
        }
        if let Some(limit) = e.downcast_ref::<ProjectLimitReached>() {
            return project_limit_reached(limit);
        }
        return internal_error(e);
    }

    // Register the primary in the live map so the subdomain resolves (waking the
    // VM on first hit once deployed).
    activate_domain(&state, &primary).await;

    info!(project_id = %id, "project created");
    (StatusCode::CREATED, Json(to_response(&project))).into_response()
}

pub(super) async fn list_projects(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
) -> impl IntoResponse {
    match state.store.list_projects_for_tenant(&tenant.id) {
        Ok(projects) => {
            let resp: Vec<ProjectResponse> = projects.iter().map(to_response).collect();
            Json(resp).into_response()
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

pub(super) async fn get_project(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.get_project(&id) {
        Ok(Some(project)) if project.tenant_id.as_deref() == Some(&tenant.id) => {
            Json(to_response(&project)).into_response()
        }
        Ok(Some(_)) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("project '{id}' not found"),
            }),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("project '{id}' not found"),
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

/// `DELETE /projects/{id}`. The row is swapped for a tombstone FIRST (one transaction), so the
/// id can't be re-registered — by anyone — until every piece of its state is gone; then the
/// cleanup runs (see `project_delete`). 204 = fully reaped; 202 = the project is deleted but
/// part of its cleanup failed and will be retried, or has to wait (the id stays reserved
/// meanwhile). What it says is for its owner. A project with mailboxes answers 409 and stays as it
/// is, unless asked with `?delete_mailboxes=true`.
pub(super) async fn delete_project(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Query(query): Query<mailbox_off::DeleteProjectQuery>,
) -> impl IntoResponse {
    // Serialize against an in-flight deploy/build/rollback so teardown can't race a deployment
    // that is mid-activation. Ownership is checked under the lock.
    let _guard = match DeployLockGuard::try_acquire(&state, &id, &tenant.id) {
        Ok(g) => g,
        Err(r) => {
            return r.into_response(
                &id,
                "a deploy/build/rollback is in progress for this project",
            );
        }
    };
    if let Err(no) = mailbox_off::tombstone(&state, &id, query.delete_mailboxes) {
        return *no;
    }
    // The tombstone dropped the stored served deployment; drop the table's copy before any
    // cleanup, and so long before the id can be registered again.
    resync_served(&state, &id);
    state.served_deployments.end(&id);
    info!(project_id = %id, "project tombstoned; reaping its state");
    let error = match finish_project_delete(&state, &id).await {
        Reaped::Wholly => return StatusCode::NO_CONTENT.into_response(),
        Reaped::Until(at) => format!(
            "project '{id}' is deleted. Its files address is being taken off the CDN, finished \
             in about {} minutes; the name can be used again a few minutes after that",
            at.saturating_sub(auth::timestamp()).div_ceil(60).max(1)
        ),
        Reaped::Held => format!(
            "project '{id}' is deleted. The name can't be used again before the platform operator \
             has checked the CDN's records, which were restored from a copy"
        ),
        Reaped::Failed => {
            format!("project '{id}' is deleted; some of its cleanup failed and is being retried")
        }
    };
    (StatusCode::ACCEPTED, Json(ErrorResponse { error })).into_response()
}

fn project_exists(id: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(ErrorResponse {
            error: format!("project '{id}' already exists"),
        }),
    )
        .into_response()
}

pub(super) fn slug(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

pub(super) async fn get_project_status(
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

    let Some(ref routing_table) = state.routing_table else {
        return Json(serde_json::json!({"status": "no routing"})).into_response();
    };

    let backend_ip = {
        let table = routing_table.read().await;
        table.get(&jkbase_common::routing::vm_key(&id)).cloned()
    };

    let Some(ip) = backend_ip else {
        return Json(serde_json::json!({"status": "not running"})).into_response();
    };

    let url = format!("http://{}:80/_jkbase/health", ip);
    match proxy_to_vm(&ip, &url).await {
        Ok(body) => (
            StatusCode::OK,
            [(hyper::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Err(_) => Json(serde_json::json!({"status": "unreachable"})).into_response(),
    }
}

pub(super) async fn get_project_logs(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    req: Request,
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

    // Served from the host-persisted log store (populated by the server's log
    // shipper), so logs remain available even while the VM is hibernated.
    let query = req.uri().query().unwrap_or("");
    let param = |key: &str| -> Option<&str> { query.split('&').find_map(|p| p.strip_prefix(key)) };
    let limit: usize = param("limit=")
        .and_then(|v| v.parse().ok())
        .unwrap_or(200)
        .min(5000);
    let since: Option<u64> = param("since=").and_then(|v| v.parse().ok());
    let service = param("service=").map(|s| s.to_string());

    match state.log_store.read(&id, limit, service.as_deref(), since) {
        Ok(lines) => (
            StatusCode::OK,
            [(hyper::header::CONTENT_TYPE, "application/json")],
            Json(lines),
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

async fn proxy_to_vm(ip: &str, url: &str) -> anyhow::Result<String> {
    let stream = tokio::net::TcpStream::connect(format!("{ip}:80")).await?;
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;
    tokio::spawn(conn);

    let req = hyper::Request::builder()
        .uri(url)
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())?;

    let resp = sender.send_request(req).await?;
    let body = http_body_util::BodyExt::collect(resp.into_body())
        .await?
        .to_bytes();
    Ok(String::from_utf8_lossy(&body).to_string())
}

fn to_response(p: &Project) -> ProjectResponse {
    ProjectResponse {
        id: p.id.clone(),
        name: p.name.clone(),
        current_version: p.current_version,
        url: if p.current_version.is_some() {
            Some(format!("https://{}.jkbase.app", p.id))
        } else {
            None
        },
        domains: p.domains.clone(),
    }
}
