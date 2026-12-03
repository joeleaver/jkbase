//! Rollback to an earlier deployment, and the lightweight restart.

use super::*;

#[derive(Deserialize)]
pub struct RollbackRequest {
    pub version: u64,
}

pub(super) async fn rollback(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(req): Json<RollbackRequest>,
) -> impl IntoResponse {
    let mut project = match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => p,
        Ok(Some(_)) | Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("project '{id}' not found"),
                }),
            )
                .into_response();
        }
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

    let target = req.version;
    let deploy_path = state
        .deploy_dir
        .join(&id)
        .join("deployments")
        .join(format!("v{target}"));
    if !deploy_path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("deployment v{target} not found for project '{id}'"),
            }),
        )
            .into_response();
    }
    if project.current_version == Some(target) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!("v{target} is already the active deployment"),
            }),
        )
            .into_response();
    }

    // Reuse the deploy lock so a rollback can't race a concurrent deploy/build/
    // rollback; the guard releases on drop, even if `do_rollback` unwinds.
    let Some(_guard) = DeployLockGuard::try_acquire(&state, &id) else {
        return (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: "a deploy or rollback is already in progress".to_string(),
            }),
        )
            .into_response();
    };

    let result = do_rollback(&state, &mut project, &deploy_path, target).await;

    match result {
        Ok(()) => (
            StatusCode::OK,
            Json(DeployResponse {
                version: target,
                project_id: id,
            }),
        )
            .into_response(),
        Err(e) => (
            deploy_error_status(&e),
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

pub(super) async fn do_rollback(
    state: &AppState,
    project: &mut Project,
    deploy_path: &std::path::Path,
    target: u64,
) -> anyhow::Result<()> {
    // Refuse BEFORE moving `live` (see `activate_deployment`): rolling back across a managed-DB
    // tier change is the same data-stranding flip as deploying one. The target dir is retained
    // history, so a refusal leaves it in place.
    validate_deployment_tree(deploy_path)?;
    precheck_deployment(state, &project.id, deploy_path).await?;

    let proj_dir = state.deploy_dir.join(&project.id);
    let before = PreActivation::capture(state, project, &proj_dir.join("live"), false).await;
    swap_live(&proj_dir, deploy_path).await?;

    project.current_version = Some(target);
    project.state = crate::store::ProjectState::Active;
    state.store.update_project(project)?;

    info!(project_id = %project.id, version = target, "rolled back");

    // Rebuild the content image from the now-current `live` and restart the VM. A refusal
    // (nothing on the runtime touched) puts `live` back, as in `activate_deployment`.
    if let Some(cb) = &state.deploy_callback
        && let Err(e) = cb(project.id.clone(), target).await
    {
        if e.downcast_ref::<DeployRefused>().is_some() {
            before.restore(state, project).await;
        }
        return Err(e);
    }

    Ok(())
}

/// Why a restart can't proceed, kept as a pure decision separate from the
/// handler's IO so it can be unit-tested (mirrors [`plan_l4_pin`]).
#[derive(Debug, PartialEq)]
pub(super) enum RestartError {
    /// The project has never been deployed — there is no live server to restart.
    NoDeployment,
}

/// Decide which deployment version a restart relaunches: the project's CURRENT
/// live version. A restart re-runs the deploy callback against the UNCHANGED
/// `live` deployment — rebuilding the per-project metadata image so the store's
/// current secrets/env are re-injected — WITHOUT a source rebuild. It is the
/// lightweight way to pick up a `jkbase secret set` (a full `deploy` rebuilds
/// from source; `rollback` moves the live version). Fails closed when nothing is
/// deployed yet.
pub(super) fn plan_restart(project: &Project) -> Result<u64, RestartError> {
    project.current_version.ok_or(RestartError::NoDeployment)
}

/// `POST /projects/{id}/restart` — relaunch the current deployment's VM with the
/// project's current secrets/env re-injected, WITHOUT rebuilding from source. The
/// metadata image (which bakes secrets) is rebuilt ONLY on deploy/rollback, so
/// before this a changed secret needed a full `jkbase deploy`; a restart applies
/// it in seconds. Owner-scoped; serialized against deploy/build/rollback.
pub(super) async fn restart(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let project = match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => p,
        Ok(Some(_)) | Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("project '{id}' not found"),
                }),
            )
                .into_response();
        }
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

    let target = match plan_restart(&project) {
        Ok(v) => v,
        Err(RestartError::NoDeployment) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: format!(
                        "project '{id}' has no deployment to restart — run `jkbase deploy` first"
                    ),
                }),
            )
                .into_response();
        }
    };

    // A project whose monthly bandwidth cap is exhausted is hibernated and its wake
    // is blocked (see the metering loop + `wake_project`'s `bandwidth_blocked` gate).
    // Restart drives the deploy callback DIRECTLY, bypassing that wake gate — so gate
    // here too, else a `jkbase restart` re-boots the blocked VM back into the routing
    // table and hands it unmetered egress for the rest of the month (the meter only
    // ever CLEARS a block, it never re-blocks an already-Running VM). Fail closed (402).
    if let Ok(Some(status)) = state.store.get_quota_status(&id)
        && status.bandwidth_blocked
    {
        return (
            StatusCode::PAYMENT_REQUIRED,
            Json(ErrorResponse {
                error: status
                    .blocked_reason
                    .unwrap_or_else(|| "monthly bandwidth cap exceeded".to_string()),
            }),
        )
            .into_response();
    }

    // Defence in depth: the live deployment's on-disk artifacts must still exist
    // (they're what the deploy callback rebuilds the metadata image from). A
    // missing dir means a corrupt/half-pruned state — fail closed rather than
    // restart into nothing.
    let deploy_path = state
        .deploy_dir
        .join(&id)
        .join("deployments")
        .join(format!("v{target}"));
    if !deploy_path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("deployment v{target} artifacts not found for project '{id}'"),
            }),
        )
            .into_response();
    }

    // Reuse the deploy lock so a restart can't race a concurrent deploy/build/
    // rollback; the guard releases on drop, even if the callback unwinds.
    let Some(_guard) = DeployLockGuard::try_acquire(&state, &id) else {
        return (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: "a deploy or rollback is already in progress".to_string(),
            }),
        )
            .into_response();
    };

    // Re-run the deploy callback against the unchanged `live` version: it rebuilds
    // the metadata image from the store's CURRENT secrets and restarts the VM. No
    // `live` symlink change (that's rollback) and no source rebuild (that's
    // deploy). `None` (e.g. tests without an orchestrator) is a no-op success.
    let result = match &state.deploy_callback {
        Some(cb) => cb(id.clone(), target).await,
        None => Ok(()),
    };

    match result {
        Ok(()) => {
            // The callback booted a fresh VM from `live` but — unlike deploy/rollback —
            // persists no store row and can't move the version. Re-read FRESH under the
            // still-held guard to (a) heal `state` to Active (restarting an idle-Hibernated
            // project leaves the row Hibernated while the VM is Running), and (b) report the
            // TRUE current version: a deploy/rollback that raced the pre-lock read would have
            // moved `live`, and the callback rebuilt from whatever `live` now points at, so
            // the fresh `current_version` is what actually booted (not the stale `target`).
            let version = match state.store.get_project(&id) {
                Ok(Some(mut p)) => {
                    if p.state != crate::store::ProjectState::Active {
                        p.state = crate::store::ProjectState::Active;
                        let _ = state.store.update_project(&p);
                    }
                    p.current_version.unwrap_or(target)
                }
                _ => target,
            };
            info!(project_id = %id, version, "restarted");
            (
                StatusCode::OK,
                Json(DeployResponse {
                    version,
                    project_id: id,
                }),
            )
                .into_response()
        }
        Err(e) => (
            deploy_error_status(&e),
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}
