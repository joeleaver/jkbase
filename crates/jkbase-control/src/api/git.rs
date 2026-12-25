//! Connected-repo build trigger (build · D): git-push credentials and the smart-HTTP git
//! server.

use super::*;

// -- Connected-repo build trigger: git-push credential management (build · D) --

/// The control-plane API origin (`https://api.{apex}`), where the `/git/{id}`
/// push endpoint lives.
fn api_base_url(state: &AppState) -> String {
    format!("https://api.{}", state.platform_domain)
}

#[derive(Serialize)]
struct GitTokenResponse {
    /// The plaintext push token — shown ONCE; jkbase keeps only its fingerprint.
    token: String,
    /// Ready-to-use remote with the token embedded: `git push <push_url> main`.
    push_url: String,
}

#[derive(Serialize)]
struct RepoTriggerStatusResponse {
    git_token_configured: bool,
    git_token_created_at: Option<u64>,
    /// Token-less push URL (the tenant supplies the token via Basic auth).
    push_url: String,
}

/// `POST /projects/{id}/repo/git-token` — mint (or rotate) the per-project
/// git-push token. The plaintext is returned once; only its SHA-256 fingerprint
/// is stored. Rotating invalidates the previous token immediately.
pub(super) async fn mint_git_token(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let project = match require_project_owner(&state, &tenant, &id) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let token = auth::generate_git_token();
    let mut cfg = state
        .store
        .get_repo_trigger(&id)
        .ok()
        .flatten()
        .unwrap_or_default();
    cfg.project_id = id.clone();
    cfg.tenant_id = project.tenant_id;
    cfg.git_token_fingerprint = Some(auth::token_fingerprint(&token));
    cfg.git_token_created_at = auth::timestamp();
    if let Err(e) = state.store.save_repo_trigger(&cfg) {
        return internal_error(e);
    }
    let push_url = format!(
        "{}/git/{id}",
        api_base_url(&state).replace("https://", &format!("https://jkbase:{token}@"))
    );
    (
        StatusCode::CREATED,
        Json(GitTokenResponse { token, push_url }),
    )
        .into_response()
}

/// `DELETE /projects/{id}/repo/git-token` — revoke the git-push token.
pub(super) async fn revoke_git_token(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_project_owner(&state, &tenant, &id) {
        return e.into_response();
    }
    let mut cfg = state
        .store
        .get_repo_trigger(&id)
        .ok()
        .flatten()
        .unwrap_or_default();
    cfg.project_id = id.clone();
    cfg.git_token_fingerprint = None;
    cfg.git_token_created_at = 0;
    if let Err(e) = state.store.save_repo_trigger(&cfg) {
        return internal_error(e);
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /projects/{id}/repo` — report whether the git-push token is configured
/// (never returns the token itself).
pub(super) async fn get_repo_trigger_status(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_project_owner(&state, &tenant, &id) {
        return e.into_response();
    }
    let cfg = state
        .store
        .get_repo_trigger(&id)
        .ok()
        .flatten()
        .unwrap_or_default();
    (
        StatusCode::OK,
        Json(RepoTriggerStatusResponse {
            git_token_configured: cfg.git_token_fingerprint.is_some(),
            git_token_created_at: (cfg.git_token_created_at != 0)
                .then_some(cfg.git_token_created_at),
            push_url: format!("{}/git/{id}", api_base_url(&state)),
        }),
    )
        .into_response()
}

// -- Smart-HTTP git server: `git push jkbase main` build trigger (build · D) --

/// The branch whose pushes trigger a build. Pushing any other branch updates the
/// bare repo but is a no-op for the build pipeline (design §9 / map gotcha).
const GIT_PUSH_TRIGGER_BRANCH: &str = "main";

/// Max concurrent `git-receive-pack` bodies in flight across the control plane.
/// Each can buffer up to `PACK_MAX_BYTES`, so this caps git-push memory; excess
/// pushes get a fast 503 rather than queueing (and holding) more memory.
pub(super) const MAX_CONCURRENT_PACKS: usize = 4;

/// Per-project on-host state root (`{deploy_dir}/..`), where the git bare repos
/// live under `git/`. Mirrors the derivation in `get_project_usage`.
pub(super) fn data_dir(state: &AppState) -> &FsPath {
    state.deploy_dir.parent().unwrap_or(&state.deploy_dir)
}

/// Extract the token a git client sends as the HTTP Basic password (any
/// username; git puts the credential in the password field).
fn basic_auth_token(headers: &HeaderMap) -> Option<String> {
    use base64::Engine as _;
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let b64 = value.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let creds = String::from_utf8(decoded).ok()?;
    let (_user, pass) = creds.split_once(':')?;
    Some(pass.to_string())
}

/// True if `id` is a well-formed project slug (the invariant `create_project`
/// enforces). Rejecting anything else keeps a crafted `{id}` (`..`, encoded `/`)
/// from ever reaching the bare-repo path join, independent of the auth gate.
pub(crate) fn is_valid_project_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 63
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Validate the presented git-push token for `project_id`. Three gates, in order:
/// the project must currently exist, its current owner must match the tenant that
/// minted the token (so a credential record outliving a delete/recreate of the
/// same slug can't authenticate a different tenant — cross-tenant takeover), and
/// the token fingerprint must match (constant-time). Looking up by the path `{id}`
/// (not by token) is O(1) and rejects a token minted for a different project.
/// Returns the owning tenant on success (a triggered build re-checks it under the deploy lock).
fn git_authenticated(state: &AppState, project_id: &str, headers: &HeaderMap) -> Option<String> {
    if !is_valid_project_id(project_id) {
        return None;
    }
    let cfg = state.store.get_repo_trigger(project_id).ok().flatten()?;
    let stored_fp = cfg.git_token_fingerprint?;
    // The project must exist now and still be owned by the token's tenant.
    let Ok(Some(project)) = state.store.get_project(project_id) else {
        return None;
    };
    if project.tenant_id.is_none() || project.tenant_id != cfg.tenant_id {
        return None;
    }
    let token = basic_auth_token(headers)?;
    ct_eq(
        auth::token_fingerprint(&token).as_bytes(),
        stored_fp.as_bytes(),
    )
    .then_some(project.tenant_id)
    .flatten()
}

/// 401 with `WWW-Authenticate` so a git client (re)sends Basic credentials.
fn git_unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            axum::http::header::WWW_AUTHENTICATE,
            "Basic realm=\"jkbase\"",
        )],
        "git authentication required",
    )
        .into_response()
}

/// 500 for the git endpoints that logs the real cause (which can include the
/// host `data_dir` path or git stderr) but returns a generic body, so a failing
/// push doesn't disclose host internals to an authenticated tenant.
fn git_internal_error(e: impl std::fmt::Display) -> Response {
    tracing::error!(error = %e, "git endpoint internal error");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
}

/// Wall-clock bound on reading a push body. Without it an authenticated client could trickle a
/// pack forever, pinning a pack permit (memory) and the project's write gate.
const PACK_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

/// The project was deleted (or changed hands) while the push was in flight.
fn git_project_gone() -> Response {
    (StatusCode::NOT_FOUND, "project not found").into_response()
}

/// Refuse a push whose build couldn't start. Plain text, which git shows its user as `remote: …`.
/// The ref must not move for one: pushing the same commit again would then build nothing.
fn git_push_refusal(state: &AppState, id: &str) -> Option<Response> {
    match state.store.bandwidth_block(id, auth::timestamp()) {
        Ok(None) => None,
        Ok(Some(why)) => Some((StatusCode::PAYMENT_REQUIRED, why).into_response()),
        Err(e) => Some(git_internal_error(e)),
    }
}

/// True if `id` still exists and is owned by `owner`. Under the project's write gate this
/// names the registration the push authenticated against (see [`crate::project_gate`]).
fn still_owned_by(state: &AppState, id: &str, owner: &str) -> bool {
    matches!(state.store.get_project(id), Ok(Some(p)) if p.tenant_id.as_deref() == Some(owner))
}

enum BodyReadError {
    TooLarge,
    Io,
}

/// Read a request body fully but abort past `cap` bytes (pack-bomb DoS — §9:
/// the generous `/build` body limit doesn't bound a streamed receive). If the
/// body is `Content-Encoding: gzip`, decompress with the SAME cap on the output
/// so a gzip bomb can't expand past the limit either.
async fn read_body_capped(
    headers: &HeaderMap,
    body: Body,
    cap: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let mut collected = Vec::new();
    let mut body = body;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| BodyReadError::Io)?;
        if let Ok(data) = frame.into_data() {
            if collected.len() + data.len() > cap {
                return Err(BodyReadError::TooLarge);
            }
            collected.extend_from_slice(&data);
        }
    }

    let is_gzip = headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("gzip"))
        .unwrap_or(false);
    if !is_gzip {
        return Ok(collected);
    }

    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::MultiGzDecoder::new(&collected[..])
        .take(cap as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| BodyReadError::Io)?;
    if out.len() > cap {
        return Err(BodyReadError::TooLarge);
    }
    Ok(out)
}

/// `GET /git/{id}/info/refs?service=git-receive-pack` — the push handshake. We
/// only serve `git-receive-pack` (pushes); clone/fetch (`git-upload-pack`) is not
/// offered.
pub(super) async fn git_info_refs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    // Inside the project's write gate (P0-DEL-1): `ensure_bare_repo` below may create the repo,
    // and must not recreate it for a project a delete is reaping. Auth runs UNDER the gate, so
    // it is the ownership check the gate protocol requires. Auth first, so every unauthorized
    // request gets a uniform 401 (and git's initial unauthenticated probe is challenged into
    // retrying with creds).
    let gate = state.project_gates.enter(&id).await;
    if git_authenticated(&state, &id, &headers).is_none() {
        return git_unauthorized();
    }
    if params.get("service").map(String::as_str) != Some("git-receive-pack") {
        return (
            StatusCode::FORBIDDEN,
            "only git-receive-pack (push) is supported",
        )
            .into_response();
    }
    if let Some(refused) = git_push_refusal(&state, &id) {
        return refused;
    }
    let repo = crate::git_http::bare_repo_path(data_dir(&state), &id);
    // A dropped request (client gone) must not leave `git init` running outside the gate.
    let advertised = in_gate(gate, async move {
        crate::git_http::ensure_bare_repo(&repo).await?;
        crate::git_http::advertise_refs(&repo).await
    })
    .await;
    match advertised {
        Ok(body) => (
            StatusCode::OK,
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    "application/x-git-receive-pack-advertisement",
                ),
                (axum::http::header::CACHE_CONTROL, "no-cache"),
            ],
            body,
        )
            .into_response(),
        Err(e) => git_internal_error(e),
    }
}

/// Run a repo write to completion on its own task, holding the project's write gate until it
/// is done. `git` runs as a child process that outlives a dropped future, so if the handler
/// were cancelled (client disconnect) mid-write, the gate would be released while git still
/// writes — and delete could reap the repo under it. The spawned task keeps the gate instead.
async fn in_gate<T: Send + 'static>(
    gate: crate::project_gate::ProjectWriteGuard,
    work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::spawn(async move {
        let r = work.await;
        drop(gate);
        r
    })
    .await
    .map_err(|e| anyhow::anyhow!("git task failed: {e}"))?
}

/// `POST /git/{id}/git-receive-pack` — receive the push, then (if the trigger
/// branch advanced) snapshot its tip and funnel it into a build.
///
/// The whole request runs inside the project's write gate (P0-DEL-1): a push that is still
/// streaming its body when the project is deleted aborts, and one past that point holds the
/// delete's cleanup off until its write is done. Nothing touches the repo until ownership has
/// been re-checked under the gate AFTER the (slow, attacker-paced) body read — otherwise a
/// push authenticated before a delete could write into the next owner's same-slug repo.
pub(super) async fn git_receive_pack(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(owner) = git_authenticated(&state, &id, &headers) else {
        return git_unauthorized();
    };
    // Bound concurrent in-flight packs (each buffers up to PACK_MAX_BYTES) before
    // reading anything, so a flood of pushes can't OOM the shared control plane.
    let Ok(_permit) = state.git_pack_permits.clone().try_acquire_owned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, "5")],
            "too many concurrent pushes, retry shortly",
        )
            .into_response();
    };
    let gate = state.project_gates.enter(&id).await;

    let read = tokio::time::timeout(
        PACK_READ_DEADLINE,
        read_body_capped(&headers, body, crate::git_http::PACK_MAX_BYTES),
    );
    let input = tokio::select! {
        r = read => match r {
            Ok(Ok(b)) => b,
            Ok(Err(BodyReadError::TooLarge)) => {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!(
                        "pack exceeds the {} byte limit",
                        crate::git_http::PACK_MAX_BYTES
                    ),
                )
                    .into_response();
            }
            Ok(Err(BodyReadError::Io)) => {
                return (StatusCode::BAD_REQUEST, "failed to read request body").into_response();
            }
            Err(_) => {
                return (StatusCode::REQUEST_TIMEOUT, "push body not received in time")
                    .into_response();
            }
        },
        // The project is being deleted: stop reading and let the cleanup proceed.
        () = gate.draining() => return git_project_gone(),
    };
    if let Err(e) = crate::git_http::check_pack_object_count(&input) {
        return (StatusCode::PAYLOAD_TOO_LARGE, e.to_string()).into_response();
    }
    // The ownership re-check the gate protocol requires, right before the first write.
    if !still_owned_by(&state, &id, &owner) {
        return git_project_gone();
    }
    // Again: the block may have begun since the handshake.
    if let Some(refused) = git_push_refusal(&state, &id) {
        return refused;
    }
    let repo = crate::git_http::bare_repo_path(data_dir(&state), &id);
    // Trigger a build only if this push advances the configured branch. The pack
    // bytes are moved into `receive_pack` (no extra copy) and dropped after.
    let repo_w = repo.clone();
    let landed = in_gate(gate, async move {
        crate::git_http::ensure_bare_repo(&repo_w).await?;
        let before = crate::git_http::branch_tip(&repo_w, GIT_PUSH_TRIGGER_BRANCH).await;
        let result = crate::git_http::receive_pack(&repo_w, input).await?;
        let after = crate::git_http::branch_tip(&repo_w, GIT_PUSH_TRIGGER_BRANCH).await;
        Ok((before, result, after))
    })
    .await;
    let (before, result, after) = match landed {
        Ok(v) => v,
        Err(e) => return git_internal_error(e),
    };
    // The push has landed and the gate is released; the build re-checks ownership under the
    // deploy lock.
    if let Some(commit) = after
        && before.as_deref() != Some(commit.as_str())
    {
        spawn_git_push_build(state.clone(), id.clone(), owner, repo.clone(), commit);
    }

    (
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/x-git-receive-pack-result",
            ),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        result,
    )
        .into_response()
}

/// Archive the pushed tip and start a build, off the git response path. A push
/// always succeeds at the git layer; the build runs asynchronously.
///
/// If the project's deploy lock is held (`Locked`), the push is *not* dropped: it is
/// marked pending and [`drain_pending_git_push`] rebuilds the latest tip when the lock
/// frees. Without this, the ref has already advanced, so re-pushing the same commit
/// would be a no-op (`before == commit`) and prod would silently stay on the old build.
fn spawn_git_push_build(
    state: Arc<AppState>,
    id: String,
    owner: String,
    repo: PathBuf,
    commit: String,
) {
    tokio::spawn(async move {
        let targz = match crate::git_http::archive_commit_targz(&repo, &commit).await {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(project = %id, error = %e, "git-push: archive failed");
                return;
            }
        };
        let mut started = start_build_job(&state, &id, &owner, targz, BuildOptions::default());
        if let Err(StartBuildError::OverQuota(why)) = &started {
            // Whatever holds the lock has the push tried once more when it ends (`Locked`).
            match record_refused_push(&state, &id, &owner, &commit, why) {
                Ok(build_id) => {
                    tracing::warn!(project = %id, build_id, reason = %why, "git-push: build refused (over quota)");
                    return;
                }
                Err(e) => started = Err(e),
            }
        }
        match started {
            Ok(build_id) => {
                tracing::info!(project = %id, build_id, commit = %commit, "git-push triggered build")
            }
            Err(StartBuildError::Locked) => {
                tracing::info!(project = %id, commit = %commit, "git-push: the project is busy; queued a rebuild of the latest tip");
                queue_git_push(&state, id, owner);
            }
            Err(StartBuildError::OverQuota(m)) => {
                tracing::warn!(project = %id, reason = %m, "git-push: build refused (over quota)")
            }
            Err(StartBuildError::Gone) => {
                tracing::warn!(project = %id, "git-push: build skipped (project deleted or changed owner)")
            }
            Err(StartBuildError::NotEnabled) => {
                tracing::warn!(project = %id, "git-push: build pipeline not enabled")
            }
            Err(StartBuildError::Internal(m)) => {
                tracing::error!(project = %id, error = %m, "git-push: failed to start build")
            }
        }
    });
}

/// Have a push rebuilt once `id`'s deploy lock frees.
pub(super) fn queue_git_push(state: &Arc<AppState>, id: String, owner: String) {
    state
        .pending_git_pushes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id.clone(), owner);
    // Freed before the push was in the queue: its holder didn't see it.
    if !DeployLockGuard::is_held(state, &id) {
        drain_pending_git_push(state, &id);
    }
}

/// The deploy lock is free: if a git push was deferred for this project, rebuild its
/// current tip, coalescing any pushes that arrived while the lock was held into a
/// single rebuild of the newest commit.
pub(super) fn drain_pending_git_push(state: &Arc<AppState>, id: &str) {
    // Without a runtime (a test's), the push stays queued for the next release.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let Some(owner) = state
        .pending_git_pushes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(id)
    else {
        return;
    };
    let (state, id) = (state.clone(), id.to_string());
    runtime.spawn(async move {
        let repo = crate::git_http::bare_repo_path(data_dir(&state), &id);
        if let Some(commit) = crate::git_http::branch_tip(&repo, GIT_PUSH_TRIGGER_BRANCH).await {
            // Queued again if the lock was taken meanwhile.
            spawn_git_push_build(state, id, owner, repo, commit);
        }
    });
}
