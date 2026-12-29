//! Rollback to an earlier deployment. (The lightweight restart lives in `restart.rs`.)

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
    // Before the lock too, so that another tenant's deploy never shows as a 409.
    match state.store.get_project(&id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(&tenant.id) => {}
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
    }

    // Reuse the deploy lock so a rollback can't race a concurrent deploy/build/
    // rollback; the guard releases on drop, even if `do_rollback` unwinds.
    // The version it is on, and what is left to go back to, are both read under it.
    let (_guard, mut project) = match DeployLockGuard::try_acquire_project(&state, &id, &tenant.id)
    {
        Ok(held) => held,
        Err(r) => return r.into_response(&id, "a deploy or rollback is already in progress"),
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
        Err(e) => deploy_error_response(&e),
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
    let access = read_rollback_access(deploy_path)?;

    let proj_dir = state.deploy_dir.join(&project.id);
    // A rollback leaves deploy-only state alone — schedules and the committed slow set. The access
    // map it may only narrow.
    let mut before =
        PreActivation::capture(state, project, &proj_dir.join("live"), false, false).await?;
    // Withdrawn before `live` moves, recorded again at the commit point (see `served.rs`).
    before.withdraw_served(state, &project.id)?;
    if let Err(e) = state.store.stage_rollback_access(project, target, &access) {
        before.reinstate_served(state, project);
        return Err(e.context("stage the rollback's access map"));
    }
    before.staged_access = Some(target);
    if let Err(e) = swap_live(&proj_dir, deploy_path).await {
        before.unstage_access(state, project);
        before.reinstate_served(state, project);
        return Err(e.into());
    }

    project.current_version = Some(target);
    project.state = crate::store::ProjectState::Active;
    state.store.update_project(project)?;

    info!(project_id = %project.id, version = target, "rolled back");

    // Rebuild the content image from the now-current `live` and restart the VM. A refusal
    // (nothing on the runtime touched) puts `live` back, as in `activate_deployment`.
    // Recording the served deployment at the commit point, as a deploy does.
    let outcome = run_deploy_callback(state, project, target).await;
    if let Err(e) = outcome.result {
        if !outcome.committed && is_refusal(&e) {
            before.restore(state, project).await;
        }
        return Err(e);
    }

    Ok(())
}
