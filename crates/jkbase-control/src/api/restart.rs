//! The lightweight restart: relaunch a project's CURRENT deployment's VM without a rebuild.
//!
//! Two callers share one gated path ([`restart_as_owner`]): the owner's
//! `POST /projects/{id}/restart`, and the host's agent watchdog ([`restart_unresponsive`]),
//! which restarts a Running VM whose agent stopped answering. Both pass the same gates —
//! bandwidth block, live artifacts present, the per-project deploy lock — so the watchdog can
//! never do what the owner couldn't.

use super::*;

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

/// Why [`restart_as_owner`] / [`restart_unresponsive`] did not restart the project.
#[derive(Debug)]
pub enum RestartRefused {
    /// No such project (or not the caller's).
    NotFound,
    /// Never deployed: nothing to restart.
    NoDeployment,
    /// Its monthly bandwidth cap is exhausted; a restart would hand it unmetered egress.
    BandwidthBlocked(String),
    /// The live deployment's on-disk artifacts are gone (corrupt/half-pruned state).
    ArtifactsMissing(u64),
    /// A deploy/build/rollback/delete holds the project's lock.
    Busy,
    /// The store couldn't be read.
    Store(String),
    /// The deploy callback ran and failed.
    Failed(anyhow::Error),
}

impl std::fmt::Display for RestartRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("project not found"),
            Self::NoDeployment => f.write_str("project has no deployment"),
            Self::BandwidthBlocked(why) => write!(f, "bandwidth blocked: {why}"),
            Self::ArtifactsMissing(v) => write!(f, "deployment v{v} artifacts not found"),
            Self::Busy => f.write_str("a deploy or rollback is already in progress"),
            Self::Store(e) => write!(f, "store: {e}"),
            Self::Failed(e) => write!(f, "restart failed: {e:#}"),
        }
    }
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
    let refused = match restart_as_owner(&state, &id, &tenant.id).await {
        Ok(version) => {
            info!(project_id = %id, version, "restarted");
            return (
                StatusCode::OK,
                Json(DeployResponse {
                    version,
                    project_id: id,
                }),
            )
                .into_response();
        }
        Err(r) => r,
    };
    let (code, error) = match refused {
        RestartRefused::NotFound => (StatusCode::NOT_FOUND, format!("project '{id}' not found")),
        RestartRefused::NoDeployment => (
            StatusCode::BAD_REQUEST,
            format!("project '{id}' has no deployment to restart — run `jkbase deploy` first"),
        ),
        RestartRefused::BandwidthBlocked(why) => (StatusCode::PAYMENT_REQUIRED, why),
        RestartRefused::ArtifactsMissing(v) => (
            StatusCode::NOT_FOUND,
            format!("deployment v{v} artifacts not found for project '{id}'"),
        ),
        RestartRefused::Busy => (
            StatusCode::CONFLICT,
            "a deploy or rollback is already in progress".to_string(),
        ),
        RestartRefused::Store(e) => (StatusCode::INTERNAL_SERVER_ERROR, e),
        RestartRefused::Failed(e) => (deploy_error_status(&e), e.to_string()),
    };
    (code, Json(ErrorResponse { error })).into_response()
}

/// Restart `id` on the host's own initiative because its agent stopped answering while its VM
/// stayed Running (the agent watchdog). Acts as the project's owner, through exactly the gates
/// an owner restart passes; a project with no owner on record is refused, not force-restarted.
pub async fn restart_unresponsive(state: &Arc<AppState>, id: &str) -> Result<u64, RestartRefused> {
    let owner = match state.store.get_project(id) {
        Ok(Some(p)) => p.tenant_id.ok_or(RestartRefused::NotFound)?,
        Ok(None) => return Err(RestartRefused::NotFound),
        Err(e) => return Err(RestartRefused::Store(e.to_string())),
    };
    let version = restart_as_owner(state, id, &owner).await?;
    info!(project_id = %id, version, "restarted by the agent watchdog");
    Ok(version)
}

/// The shared restart path: every gate, then the deploy callback under the deploy lock.
/// Returns the version that actually booted.
async fn restart_as_owner(
    state: &Arc<AppState>,
    id: &str,
    owner: &str,
) -> Result<u64, RestartRefused> {
    let project = match state.store.get_project(id) {
        Ok(Some(p)) if p.tenant_id.as_deref() == Some(owner) => p,
        Ok(_) => return Err(RestartRefused::NotFound),
        Err(e) => return Err(RestartRefused::Store(e.to_string())),
    };
    let target = plan_restart(&project).map_err(|RestartError::NoDeployment| {
        RestartRefused::NoDeployment
    })?;

    // A project whose monthly bandwidth cap is exhausted is hibernated and its wake
    // is blocked (see the metering loop + `wake_project`'s `bandwidth_blocked` gate).
    // Restart drives the deploy callback DIRECTLY, bypassing that wake gate — so gate
    // here too, else a restart re-boots the blocked VM back into the routing
    // table and hands it unmetered egress for the rest of the month (the meter only
    // ever CLEARS a block, it never re-blocks an already-Running VM). Fail closed (402).
    if let Ok(Some(status)) = state.store.get_quota_status(id)
        && status.bandwidth_blocked
    {
        return Err(RestartRefused::BandwidthBlocked(
            status
                .blocked_reason
                .unwrap_or_else(|| "monthly bandwidth cap exceeded".to_string()),
        ));
    }

    // Defence in depth: the live deployment's on-disk artifacts must still exist
    // (they're what the deploy callback rebuilds the metadata image from). A
    // missing dir means a corrupt/half-pruned state — fail closed rather than
    // restart into nothing.
    let deploy_path = state
        .deploy_dir
        .join(id)
        .join("deployments")
        .join(format!("v{target}"));
    if !deploy_path.exists() {
        return Err(RestartRefused::ArtifactsMissing(target));
    }

    // Reuse the deploy lock so a restart can't race a concurrent deploy/build/
    // rollback; the guard releases on drop, even if the callback unwinds.
    let _guard = DeployLockGuard::try_acquire(state, id, owner).map_err(|r| match r {
        LockRefused::Busy => RestartRefused::Busy,
        LockRefused::Gone => RestartRefused::NotFound,
        LockRefused::Store(e) => RestartRefused::Store(e),
    })?;

    // Re-run the deploy callback against the unchanged `live` version: it rebuilds
    // the metadata image from the store's CURRENT secrets and restarts the VM. No
    // `live` symlink change (that's rollback) and no source rebuild (that's
    // deploy). `None` (e.g. tests without an orchestrator) is a no-op success.
    if let Some(cb) = &state.deploy_callback {
        // Not an activation: the served deployment (the version already live) is unchanged.
        cb(id.to_string(), target, DeployCommit::unobserved())
            .await
            .map_err(RestartRefused::Failed)?;
    }

    // The callback booted a fresh VM from `live` but — unlike deploy/rollback —
    // persists no store row and can't move the version. Re-read FRESH under the
    // still-held guard to (a) heal `state` to Active (restarting an idle-Hibernated
    // project leaves the row Hibernated while the VM is Running), and (b) report the
    // TRUE current version: a deploy/rollback that raced the pre-lock read would have
    // moved `live`, and the callback rebuilt from whatever `live` now points at, so
    // the fresh `current_version` is what actually booted (not the stale `target`).
    Ok(match state.store.get_project(id) {
        Ok(Some(mut p)) => {
            if p.state != crate::store::ProjectState::Active {
                p.state = crate::store::ProjectState::Active;
                let _ = state.store.update_project(&p);
            }
            p.current_version.unwrap_or(target)
        }
        _ => target,
    })
}
