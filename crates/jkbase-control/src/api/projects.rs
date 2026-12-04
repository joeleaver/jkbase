//! Project creation, listing, lookup, deletion, status and logs.

use super::*;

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

    if state.store.get_project(&id).ok().flatten().is_some() {
        return (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: format!("project '{id}' already exists"),
            }),
        )
            .into_response();
    }

    // Defense-in-depth: a crashed/interrupted teardown of a prior same-slug project
    // could have left orphaned per-id state — tenant env secrets, S3 access keys, or
    // the object-store root — that the deploy/auth paths would otherwise serve to the
    // NEW owner (cross-tenant inheritance). Purge it before the slug is reused.
    let _ = state.store.delete_all_secrets(&id);
    let _ = state.store.delete_all_access_keys(&id);
    let _ = state.store.remove_all_port_allocations(&id);
    let _ = state.store.delete_l4_transit_secret(&id);
    let _ = state.store.delete_all_db_access_keys(&id);
    let _ = state.store.delete_db_splice_secret(&id);
    let _ = state.store.delete_deployed_tier(&id);
    let _ = state.store.delete_deploy_version_hwm(&id);
    // An admin-granted L4 egress override is per-slug, so an interrupted teardown would hand the
    // grant to the new owner of the name.
    let _ = state.store.remove_l4_egress_limits(&id);
    // Managed-DB backups ([RB11]): drop the admin token + catalog rows, and reap the backup
    // blobs, so a recreated same-slug project can't inherit a prior tenant's snapshots.
    let _ = state.store.delete_db_admin_token(&id);
    let _ = state.store.delete_all_db_backups(&id);
    let _ = std::fs::remove_dir_all(data_dir(&state).join("db-backups").join(&id));
    // jkbase-Auth (P3): drop the project's signing key + all issuer keys so a recreated same-slug
    // project starts with a fresh keypair and can't inherit a prior tenant's issuer credential
    // (P0-AUTH-3); any token still bearing an old kid then fails closed (unknown kid).
    let _ = state.store.delete_signing_key(&id);
    let _ = state.store.delete_all_issuer_keys(&id);
    // [R5] Drop any LIVE managed-DB relay for this project now that its credentials are gone.
    if let Some(cb) = &state.db_revoke_callback {
        cb(DbRevokeScope::Project(id.clone()));
    }
    let _ = tokio::fs::remove_dir_all(data_dir(&state).join("objectstore").join(&id)).await;

    // Claim the project's primary subdomain (host-key == project id). This also
    // reserves the name in the unified hostname namespace.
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

    if let Err(e) = state.store.create_project(&project) {
        // Roll back the claim — only while it is still ours (a racing remove + re-claim may
        // already have handed the name to someone else).
        let _ = state
            .store
            .remove_domain_if_owned(&id, &primary.tenant_id, &id);
        // A row for the slug appeared after the existence check above (or outlived its primary
        // domain claim): the same conflict as that check. The store refused without touching
        // the row, so it keeps its own incarnation; only our claim is rolled back.
        if crate::store::is_project_exists(&e) {
            return (
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    error: format!("project '{id}' already exists"),
                }),
            )
                .into_response();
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

pub(super) async fn delete_project(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.store.get_project(&id) {
        Ok(Some(project)) if project.tenant_id.as_deref() == Some(&tenant.id) => {
            // Serialize against an in-flight deploy/build/rollback for this project
            // so teardown can't race a deployment that is mid-activation.
            let Some(_guard) = DeployLockGuard::try_acquire(&state, &id) else {
                return (
                    StatusCode::CONFLICT,
                    Json(ErrorResponse {
                        error: "a deploy/build/rollback is in progress for this project"
                            .to_string(),
                    }),
                )
                    .into_response();
            };
            match state.store.delete_project(&id) {
                Ok(_) => {
                    if let Err(e) = state.log_store.clear(&id) {
                        tracing::warn!(project_id = %id, error = %e, "failed to clear project logs");
                    }
                    if let Ok(deployments) = state.store.list_deployments(&id) {
                        for d in deployments {
                            let _ = state.store.remove_deployment(&id, d.version);
                        }
                    }
                    // Drop any cron schedules so the host scheduler stops firing.
                    if let Ok(schedules) = state.store.list_schedules_for_project(&id) {
                        for s in schedules {
                            let _ = state.store.remove_schedule(&id, &s.function);
                        }
                    }
                    // Drop metering buckets + quota override + enforcement state.
                    let _ = state.store.purge_usage(&id);
                    let _ = state.store.remove_quota(&id);
                    let _ = state.store.remove_quota_status(&id);
                    // ...including any admin-granted L4 egress override. Project ids are a GLOBAL
                    // first-come slug namespace, so leaving this row behind lets the next tenant to
                    // claim the slug inherit a raised aggregate they were never vetted for — with
                    // no admin action and nothing in the log.
                    let _ = state.store.remove_l4_egress_limits(&id);
                    // Purge the project's secrets so a recreated project of the same
                    // slug can't inherit them — the deploy path injects secrets into the
                    // container env, so a stale secret would leak to a new tenant.
                    let _ = state.store.delete_all_secrets(&id);
                    // Revoke all object-store access keys + purge the project's
                    // object-store root, same reasoning as secrets: a recreated
                    // same-slug project must not inherit a prior tenant's S3
                    // credentials or stored objects (keys gate cross-tenant access).
                    let _ = state.store.delete_all_access_keys(&id);
                    // Same reasoning for the managed-DB reach-plane keys: a recreated
                    // same-slug project must not inherit a prior tenant's DB credential.
                    let _ = state.store.delete_all_db_access_keys(&id);
                    let _ = state.store.delete_db_splice_secret(&id);
                    let _ = state.store.delete_deployed_tier(&id);
                    let _ = state.store.delete_deploy_version_hwm(&id);
                    // Managed-DB backups ([RB11]): admin token + catalog rows + backup blobs.
                    let _ = state.store.delete_db_admin_token(&id);
                    let _ = state.store.delete_all_db_backups(&id);
                    let _ =
                        tokio::fs::remove_dir_all(data_dir(&state).join("db-backups").join(&id))
                            .await;
                    // jkbase-Auth (P3): drop the signing key + all issuer keys so a recreated
                    // same-slug project starts fresh and can't inherit a prior issuer credential
                    // (P0-AUTH-3); any token bearing an old kid fails closed.
                    let _ = state.store.delete_signing_key(&id);
                    let _ = state.store.delete_all_issuer_keys(&id);
                    // [R5] Drop any LIVE managed-DB relay now that credentials are gone.
                    if let Some(cb) = &state.db_revoke_callback {
                        cb(DbRevokeScope::Project(id.clone()));
                    }
                    let _ =
                        tokio::fs::remove_dir_all(data_dir(&state).join("objectstore").join(&id))
                            .await;
                    // Reap the git-push credential + bare repo so a recreated
                    // project of the same slug can't inherit a prior tenant's
                    // token or pushed objects (the auth tenant-check is the
                    // primary guard; this is cleanup + disk reclaim).
                    let _ = state.store.delete_repo_trigger(&id);
                    let _ = tokio::fs::remove_dir_all(crate::git_http::bare_repo_path(
                        data_dir(&state),
                        &id,
                    ))
                    .await;
                    // Release all claimed hostnames so they can't be taken over
                    // or left dangling in the routing maps.
                    // Conditional: a row taken over by another tenant since the
                    // listing is theirs now and stays.
                    if let Ok(domains) = state.store.list_domains_for_project(&id) {
                        for d in domains {
                            if let Ok(true) =
                                state.store.remove_domain_if_owned(&d.host, &d.tenant_id, &id)
                            {
                                deactivate_host(&state, &d.host).await;
                            }
                        }
                    }
                    // Stop the VM, free the IP/TAP, and remove on-disk artifacts.
                    // Best-effort: a failure is reconciled by the boot-time orphan
                    // sweep, so it must not fail the delete.
                    if let Some(cb) = &state.teardown_callback
                        && let Err(e) = cb(id.clone()).await
                    {
                        tracing::warn!(project_id = %id, error = %e, "project teardown failed; boot-time orphan sweep will reconcile");
                    }
                    info!(project_id = %id, "project deleted");
                    StatusCode::NO_CONTENT.into_response()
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
        Ok(_) => (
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
        table.get(&id).cloned()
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
