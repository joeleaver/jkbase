//! Server-side builds: starting, running and reporting build jobs.

use super::*;

/// 202 response to `POST /build`: the build runs asynchronously; poll the
/// build-job resource at `GET /projects/{id}/builds/{build_id}` for status.
#[derive(Serialize)]
pub struct BuildStartedResponse {
    pub build_id: u64,
    pub project_id: String,
    /// Whether this build runs cold (`?no_cache=true`, honoured). Echoed so the CLI can tell a
    /// server that ignored the flag (one that predates it) from one that took it.
    pub no_cache: bool,
}

/// `POST /projects/{id}/build` — the one build-pipeline intake funnel. Accepts a
/// gzipped source tarball, registers a build job, and fans out per-target build
/// VMs asynchronously (design §4/§12). Returns 202 immediately; the client polls
/// the build-job resource. Reuses `deploy_locks` (serialize per project), the
/// 2 GiB body limit, and the storage-quota 402 in the shared deploy tail.
pub(super) async fn build(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Query(q): Query<BuildQuery>,
    body: Bytes,
) -> impl IntoResponse {
    if let Err(e) = require_project_owner(&state, &tenant, &id) {
        return e.into_response();
    }
    let options = q.options();
    match start_build_job(&state, &id, &tenant.id, body.to_vec(), options) {
        Ok(build_id) => (
            StatusCode::ACCEPTED,
            Json(BuildStartedResponse {
                build_id,
                project_id: id,
                no_cache: options.no_cache,
            }),
        )
            .into_response(),
        Err(e) => e.into_response(),
    }
}

/// `POST /projects/{id}/build?rebuild=true&no_cache=true` — skip per-target build reuse
/// (`rebuild`), or build cold (`no_cache`: no reuse, and each target's persistent build cache
/// deleted first). Accepts the usual spellings (`true`/`1`/`yes`/`on`); anything else is false
/// rather than a 400, so a flag can never fail the deploy over its syntax.
#[derive(Deserialize, Default)]
pub(super) struct BuildQuery {
    #[serde(default)]
    rebuild: Option<String>,
    #[serde(default)]
    no_cache: Option<String>,
}

impl BuildQuery {
    fn options(&self) -> BuildOptions {
        BuildOptions {
            rebuild: query_flag(self.rebuild.as_deref()),
            no_cache: query_flag(self.no_cache.as_deref()),
        }
    }
}

fn query_flag(v: Option<&str>) -> bool {
    matches!(
        v.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("true" | "1" | "yes" | "on" | "")
    )
}

/// Why the shared build funnel refused to start a job.
pub(super) enum StartBuildError {
    /// The server-side build pipeline isn't enabled (`build_callback` is None).
    NotEnabled,
    /// The project is at its build-minute or over its bandwidth cap (pre-build 402 gate).
    OverQuota(String),
    /// A deploy/build/rollback is already running for this project.
    Locked,
    /// Under the lock the project is gone or no longer the trigger's owner's (deleted, or
    /// deleted and re-registered by another tenant): nothing may be built for it.
    Gone,
    /// A store error allocating/persisting the build record.
    Internal(String),
}

impl StartBuildError {
    fn into_response(self) -> axum::response::Response {
        match self {
            StartBuildError::NotEnabled => (
                StatusCode::NOT_IMPLEMENTED,
                Json(ErrorResponse {
                    error: "server-side build pipeline is not enabled".to_string(),
                }),
            )
                .into_response(),
            StartBuildError::OverQuota(msg) => (
                StatusCode::PAYMENT_REQUIRED,
                Json(ErrorResponse { error: msg }),
            )
                .into_response(),
            StartBuildError::Locked => (
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    error: "a deploy or build is already in progress".to_string(),
                }),
            )
                .into_response(),
            StartBuildError::Gone => (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: "project not found".to_string(),
                }),
            )
                .into_response(),
            StartBuildError::Internal(msg) => internal_error(msg),
        }
    }
}

impl From<LockRefused> for StartBuildError {
    fn from(refused: LockRefused) -> Self {
        match refused {
            LockRefused::Busy => Self::Locked,
            LockRefused::Gone => Self::Gone,
            LockRefused::Store(e) => Self::Internal(e),
        }
    }
}

/// The one build-pipeline funnel shared by every trigger (CLI `POST /build`,
/// git-push): enforce the pre-build 402 gate, serialize per project,
/// allocate a build id, persist a `Queued` record, and spawn the background job.
/// Ownership/authentication is the caller's responsibility. Returns the new
/// build id. The `DeployLockGuard` is moved into the spawned task and releases
/// on drop — including on panic-unwind, so a wedged build can't lock the project
/// forever.
pub(super) fn start_build_job(
    state: &Arc<AppState>,
    id: &str,
    owner: &str,
    source_tar_gz: Vec<u8>,
    options: BuildOptions,
) -> Result<u64, StartBuildError> {
    if state.build_callback.is_none() {
        return Err(StartBuildError::NotEnabled);
    }

    // What it builds couldn't start: refused before it costs build minutes.
    match state.store.bandwidth_block(id, auth::timestamp()) {
        Ok(None) => {}
        Ok(Some(why)) => return Err(StartBuildError::OverQuota(why)),
        Err(e) => return Err(StartBuildError::Internal(e.to_string())),
    }

    // Pre-build 402 gate: a project already at its build-minute cap can't launch
    // (prevents launch-storms — threat-model P1-4; the build VM is metered on
    // exit, but the gate must debit before launch). deploy_locks already
    // serializes builds per project, so this MTD check can't be raced past.
    {
        let month_start = crate::store::month_start_epoch(auth::timestamp());
        let used = state
            .store
            .sum_month_to_date(id, month_start)
            .map(|m| m.build_seconds)
            .unwrap_or(0);
        let cap = state
            .store
            .get_quota(id)
            .map(|q| q.build_seconds_per_month)
            .unwrap_or(crate::store::DEFAULT_QUOTA.build_seconds_per_month);
        if used >= cap {
            return Err(StartBuildError::OverQuota(format!(
                "build-minute quota exceeded: {used} of {cap} build-seconds used this month"
            )));
        }
    }

    // The owner is re-checked UNDER the lock (see `DeployLockGuard::try_acquire`): a git-push
    // rebuild drained after a delete must never build — and so recreate state — for the id.
    let guard = DeployLockGuard::try_acquire(state, id, owner)?;

    let build_id =
        record_build(state, id, |_| {}).map_err(|e| StartBuildError::Internal(e.to_string()))?;

    let state_bg = state.clone();
    let id_bg = id.to_string();
    tokio::spawn(async move {
        {
            // Released on completion OR panic-unwind of the build task. P0-BC-2: held across the
            // WHOLE job, including the orchestrator's build-cache promotion, which is what makes
            // `DELETE` (409 while held) unable to purge `buildcache/{id}` — and the slug unable
            // to be re-registered — under a build that is still writing there.
            let _guard = guard;
            let lock = _guard.witness();
            run_build_job(
                state_bg.clone(),
                &id_bg,
                build_id,
                source_tar_gz,
                options,
                lock,
            )
            .await;
        }
        // Lock is free now: rebuild the latest tip if a git push was deferred
        // while this build held the lock (coalesced; no-op otherwise).
        drain_pending_git_push(state_bg, id_bg).await;
    });

    Ok(build_id)
}

/// Put a new build of `id` on record, `Queued` unless `f` says otherwise. Under the deploy lock, as
/// a record must not outlive its project.
fn record_build(
    state: &AppState,
    id: &str,
    f: impl FnOnce(&mut BuildRecord),
) -> anyhow::Result<u64> {
    let build_id = state.store.next_build_id(id)?;
    let now = auth::timestamp();
    let mut rec = BuildRecord {
        project_id: id.to_string(),
        build_id,
        phase: BuildPhase::Queued,
        targets: Vec::new(),
        log_tail: String::new(),
        phase_timings_ms: Default::default(),
        deployed_version: None,
        error: None,
        source_commit: None,
        build_timeout_secs: None,
        notes: Vec::new(),
        created_at: now,
        updated_at: now,
    };
    f(&mut rec);
    state.store.save_build(&rec)?;
    Ok(build_id)
}

/// Leave a failed build for a push that was accepted and then refused its build: git has long
/// answered its user, and pushing `commit` again would build nothing.
pub(super) fn record_refused_push(
    state: &Arc<AppState>,
    id: &str,
    owner: &str,
    commit: &str,
    why: &str,
) -> Result<u64, StartBuildError> {
    let _guard = DeployLockGuard::try_acquire(state, id, owner)?;
    record_build(state, id, |r| {
        r.phase = BuildPhase::Failed;
        r.source_commit = Some(commit.to_string());
        r.error = Some(format!(
            "{why}. The push of {commit} was not built: once it can be, push a new commit or run \
             `jkbase deploy`"
        ));
    })
    .map_err(|e| StartBuildError::Internal(e.to_string()))
}

/// Re-read the latest build record, apply `f`, stamp `updated_at`, and persist.
/// Re-reading each time preserves concurrent per-target writes from the server
/// orchestrator — control only mutates at phase boundaries, so they don't overlap.
fn update_build(
    state: &AppState,
    project_id: &str,
    build_id: u64,
    f: impl FnOnce(&mut BuildRecord),
) {
    match state.store.get_build(project_id, build_id) {
        Ok(Some(mut r)) => {
            f(&mut r);
            r.updated_at = auth::timestamp();
            if let Err(e) = state.store.save_build(&r) {
                tracing::warn!(project_id, build_id, error = %e, "failed to persist build record");
            }
        }
        Ok(None) => tracing::warn!(project_id, build_id, "build record vanished mid-update"),
        Err(e) => tracing::warn!(project_id, build_id, error = %e, "failed to read build record"),
    }
}

/// Drive one build job to a terminal state: fan out per-target build VMs (via the
/// server-provided callback), then on success hand the assembled artifacts to the
/// shared deploy tail. Atomic — any target failure fails the whole build and no
/// `live` swap happens (design §12). Always leaves the record Succeeded or Failed.
pub(super) async fn run_build_job(
    state: Arc<AppState>,
    project_id: &str,
    build_id: u64,
    source_tar_gz: Vec<u8>,
    options: BuildOptions,
    lock: DeployLockWitness,
) {
    update_build(&state, project_id, build_id, |r| {
        r.phase = BuildPhase::Building
    });

    let Some(cb) = state.build_callback.clone() else {
        update_build(&state, project_id, build_id, |r| {
            r.phase = BuildPhase::Failed;
            r.error = Some("build pipeline not enabled".to_string());
        });
        return;
    };

    let fanout_start = std::time::Instant::now();
    let ctx = BuildContext {
        project_id: project_id.to_string(),
        build_id,
        source_tar_gz,
        options,
        lock,
    };
    let staged = match cb(ctx).await {
        Ok(p) => p,
        Err(e) => {
            // The full error (with the build log tail) goes to the build record the CLI
            // polls; the journal gets a short summary, so an operator reading the server log
            // sees WHY a build failed instead of only "build VM exited cleanly". Parts of it
            // are guest-written (artifact names, digests), so it is bounded and logged with
            // `?` (quoted + escaped): a hostile build can't forge fields or lines.
            let summary = format!("{e:#}");
            tracing::warn!(
                project_id,
                build_id,
                error = ?log_summary(&summary),
                "build failed"
            );
            update_build(&state, project_id, build_id, |r| {
                r.phase = BuildPhase::Failed;
                r.error = Some(format!("build failed: {e:#}"));
            });
            return;
        }
    };
    let fanout_ms = fanout_start.elapsed().as_millis() as u64;

    let mut project = match state.store.get_project(project_id) {
        Ok(Some(p)) => p,
        _ => {
            update_build(&state, project_id, build_id, |r| {
                r.phase = BuildPhase::Failed;
                r.error = Some("project not found at activation".to_string());
            });
            return;
        }
    };

    let activate_start = std::time::Instant::now();
    match activate_deployment(&state, &mut project, &staged, ActivationKind::Deploy).await {
        Ok(Activated {
            version,
            layer_cache_note,
        }) => {
            let activate_ms = activate_start.elapsed().as_millis() as u64;
            update_build(&state, project_id, build_id, |r| {
                r.phase = BuildPhase::Succeeded;
                r.deployed_version = Some(version);
                r.notes.extend(layer_cache_note.clone());
                r.phase_timings_ms.insert("fanout".to_string(), fanout_ms);
                r.phase_timings_ms
                    .insert("activate".to_string(), activate_ms);
            });
            info!(
                project_id,
                build_id, version, "build succeeded; deployment activated"
            );
        }
        Err(e) => {
            update_build(&state, project_id, build_id, |r| {
                r.phase = BuildPhase::Failed;
                r.error = Some(format!("activation failed: {e:#}"));
                r.phase_timings_ms.insert("fanout".to_string(), fanout_ms);
            });
        }
    }

    let _ = state.store.prune_builds(project_id, 20);
}

/// `GET /projects/{id}/builds/{build_id}` — one build job's terminal/in-flight
/// status, per-target sub-status, captured log tail, and per-phase timings.
pub(super) async fn get_build(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, build_id)): Path<(String, u64)>,
) -> impl IntoResponse {
    if let Err(e) = require_project_owner(&state, &tenant, &id) {
        return e.into_response();
    }
    match state.store.get_build(&id, build_id) {
        Ok(Some(rec)) => (StatusCode::OK, Json(rec)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: format!("build {build_id} not found"),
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

/// `GET /projects/{id}/builds` — build history, newest first.
pub(super) async fn list_builds(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_project_owner(&state, &tenant, &id) {
        return e.into_response();
    }
    match state.store.list_builds(&id) {
        Ok(builds) => (StatusCode::OK, Json(builds)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

/// The first line of a build error, cut to [`LOG_SUMMARY_MAX`] chars, for the journal.
pub(super) fn log_summary(error: &str) -> String {
    let line = error.lines().next().unwrap_or_default();
    let mut out: String = line.chars().take(LOG_SUMMARY_MAX).collect();
    if line.chars().count() > LOG_SUMMARY_MAX {
        out.push('…');
    }
    out
}
pub(super) const LOG_SUMMARY_MAX: usize = 256;
