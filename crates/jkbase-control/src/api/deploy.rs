//! Tarball deploys: refusal checks, the deploy endpoint, deployment history and pruning.

use super::*;

#[derive(Serialize)]
pub struct DeployResponse {
    pub version: u64,
    pub project_id: String,
}

/// A deploy/rollback refused before it touched the runtime — by the activation checks, the
/// server's [`DeployPrecheckCallback`], or a [`DeployCallback`] that bailed BEFORE any teardown
/// (the server returns this type only from such exits). The project ends on its previous
/// version: a refusal from the deploy callback, which runs after the `live` swap, makes the
/// control plane undo the activation. HTTP 409 (the request conflicts with the project's current
/// state, e.g. its managed-DB tier, or a wake still in flight), not 500.
#[derive(Debug)]
pub struct DeployRefused(pub String);

impl std::fmt::Display for DeployRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for DeployRefused {}

/// A [`DeployRefused`] for the lack of something that the host will have again by itself, soon.
/// The project is left just the same; HTTP 503 with a `Retry-After`.
#[derive(Debug)]
pub struct HostFull(pub String);

impl std::fmt::Display for HostFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for HostFull {}

/// A slot rests for a minute or so before it is free again.
const HOST_FULL_RETRY_SECS: &str = "60";

/// Whether `e` says that the runtime wasn't touched.
pub(super) fn is_refusal(e: &anyhow::Error) -> bool {
    e.is::<DeployRefused>() || e.is::<HostFull>()
}

/// The answer to a deploy, rollback or restart that failed with `e`.
pub(super) fn deploy_error_response(e: &anyhow::Error) -> Response {
    let error = e.to_string();
    let mut r = (deploy_error_status(e), Json(ErrorResponse { error })).into_response();
    if e.is::<HostFull>() {
        let secs = axum::http::HeaderValue::from_static(HOST_FULL_RETRY_SECS);
        r.headers_mut().insert(axum::http::header::RETRY_AFTER, secs);
    }
    r
}

/// HTTP status for a deploy/rollback error: the typed refusals keep their meaning, everything
/// else is a 500.
pub(super) fn deploy_error_status(e: &anyhow::Error) -> StatusCode {
    if e.downcast_ref::<QuotaExceeded>().is_some() {
        StatusCode::PAYMENT_REQUIRED
    } else if e.downcast_ref::<DeployRefused>().is_some() {
        StatusCode::CONFLICT
    } else if e.is::<HostFull>() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// Refuse a deployment tree that would make the host follow a tenant-planted symlink. A raw
/// `POST /deploy` tarball is unpacked as-is, and tar keeps symlink entries with ANY target
/// (it only fences hardlinks and writes inside the destination). The `_`-prefixed entries are
/// platform sidecars the HOST reads, copies and rewrites (`_servers/*.json` secrets injection,
/// `_functions/*.json` credential binding, `_layers/*` drive attach, `_database*` staging into
/// the DB VM, `_servers/*.tar.gz` extraction): a symlink there points those root-privileged
/// operations at another tenant's files or the host's. So no symlink may sit at or under one —
/// except inside a `_servers/<name>/` rootfs dir, which only ever ships into the guest (copied
/// link-for-link) and whose absolute links are meant to resolve there. Tenant content outside
/// the sidecars (static sites) is likewise copied link-for-link and never read by the host.
/// Run before anything reads the tree, and on rollback targets (they may predate this check).
pub(super) fn validate_deployment_tree(dir: &std::path::Path) -> anyhow::Result<()> {
    fn walk(path: &std::path::Path, rel: &std::path::Path, rootfs_ok: bool) -> anyhow::Result<()> {
        let ft = std::fs::symlink_metadata(path)?.file_type();
        if ft.is_symlink() {
            return Err(DeployRefused(format!(
                "deployment contains a symlink at {} — platform files (`_`-prefixed) must be \
                 regular files or directories",
                rel.display()
            ))
            .into());
        }
        if ft.is_dir() {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let child_rel = rel.join(entry.file_name());
                // `_servers/<name>/` is a server rootfs: its contents are guest-only.
                let child_is_rootfs = rootfs_ok
                    && entry
                        .file_type()
                        .is_ok_and(|t| t.is_dir() && !t.is_symlink());
                if child_is_rootfs {
                    continue;
                }
                walk(&entry.path(), &child_rel, false)?;
            }
        }
        Ok(())
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with('_') {
            continue;
        }
        walk(
            &entry.path(),
            std::path::Path::new(&name),
            name == "_servers",
        )?;
    }
    Ok(())
}

/// Refuse an uploaded tree whose `_sites.json` / `_routes.json` the strict routing parsers
/// (`jkbase_routing::tables`) refuse: too large, too many entries, or a site name that is not
/// one plain component. A manifest build is held to the same rules by `validate_manifest`; a
/// raw upload writes these tables itself, so they are checked here, before the tree goes live.
/// Without this such a deploy would be accepted and then serve nothing from any host-side
/// reader of the tables. Only new uploads are checked: a tree already live (rollback, schema
/// push) keeps serving, since the in-VM agent parses these tables as leniently as it always has.
///
/// Opened `O_NOFOLLOW`: this runs before [`validate_deployment_tree`], and a refusal echoes a
/// site name, so a symlinked table must never be read through (it could name another tenant's);
/// it is left to that check, which refuses it.
pub(super) fn validate_routing_tables(dir: &std::path::Path) -> anyhow::Result<()> {
    use jkbase_routing::tables::{MAX_TABLE_BYTES, TableError, parse_routes, parse_sites};
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    fn check(
        dir: &std::path::Path,
        file: &str,
        parse: fn(&[u8]) -> Result<(), TableError>,
    ) -> anyhow::Result<()> {
        let refuse = |why: String| DeployRefused(format!("{file} refused: {why}"));
        let f = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(file))
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            // A symlink (ELOOP under O_NOFOLLOW) is never read: activation's
            // `validate_deployment_tree` refuses every `_`-prefixed symlink.
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(()),
            Err(_) => return Err(refuse("not a regular file".into()).into()),
        };
        if !f.metadata()?.is_file() {
            return Err(refuse("not a regular file".into()).into());
        }
        // One byte past the limit, so an oversized table is refused without reading it all.
        let mut bytes = Vec::new();
        f.take(MAX_TABLE_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        parse(&bytes).map_err(|e| refuse(e.to_string()).into())
    }
    check(dir, "_sites.json", |b| parse_sites(b).map(drop))?;
    check(dir, "_routes.json", |b| parse_routes(b).map(drop))
}

/// Unpack each `_servers/<name>.tar.gz` into `_servers/<name>/`. `<name>` is tenant-chosen, so it
/// must be a plain server name: `_servers/...tar.gz` would otherwise extract into `_servers/..`
/// (the deployment ROOT) and plant symlinked sidecars after [`validate_deployment_tree`] ran.
/// tar-rs keeps every entry inside its destination, so a safe `<name>` confines the archive to
/// that guest-only rootfs dir. The list is taken before extracting, so nothing an archive adds
/// is itself opened, and only regular files are opened.
pub(super) fn extract_server_rootfs(servers_dir: &std::path::Path) -> anyhow::Result<()> {
    if !std::fs::symlink_metadata(servers_dir).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    let mut tarballs = Vec::new();
    for entry in std::fs::read_dir(servers_dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "gz") {
            tarballs.push(path);
        }
    }
    for path in tarballs {
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let name = file_name.strip_suffix(".tar.gz").unwrap_or_default();
        let plain = !name.is_empty()
            && name.len() <= 64
            && !name.starts_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
        if !plain || name.contains("..") {
            return Err(DeployRefused(format!(
                "server rootfs archive `_servers/{file_name}` has an invalid server name"
            ))
            .into());
        }
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            return Err(
                DeployRefused(format!("`_servers/{file_name}` is not a regular file")).into(),
            );
        }
        let extract_dir = servers_dir.join(name);
        info!(server = %name, "extracting server rootfs on host");
        std::fs::create_dir_all(&extract_dir)?;
        let file = std::fs::File::open(&path)?;
        let gz = flate2::read::GzDecoder::new(file);
        let mut archive = tar::Archive::new(gz);
        archive.set_preserve_permissions(true);
        archive.unpack(&extract_dir)?;
        std::fs::remove_file(&path)?;
    }
    Ok(())
}

/// Run the refusal checks a deployment meets before `live` moves to it: the bandwidth cap, which the
/// project may have gone over since its deploy began, then the server's against `deployment_dir`
/// (see [`DeployPrecheckCallback`]).
pub(super) async fn precheck_deployment(
    state: &AppState,
    project_id: &str,
    deployment_dir: &std::path::Path,
) -> anyhow::Result<()> {
    may_start(state, project_id)?;
    if let Some(cb) = &state.deploy_precheck_callback {
        cb(project_id.to_string(), deployment_dir.to_path_buf())
            .await
            .map_err(|e| DeployRefused(format!("{e:#}")))?;
    }
    Ok(())
}

pub(super) async fn deploy(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    body: Bytes,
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

    // Serialize against concurrent deploy/build/rollback; the guard releases the
    // lock on drop, even if `do_deploy` unwinds.
    let (_guard, mut project) = match DeployLockGuard::try_acquire_project(&state, &id, &tenant.id)
    {
        Ok(held) => held,
        Err(r) => return r.into_response(&id, "deploy already in progress"),
    };

    let result = do_deploy(&state, &mut project, &body).await;

    match result {
        Ok(version) => (
            StatusCode::OK,
            Json(DeployResponse {
                version,
                project_id: id,
            }),
        )
            .into_response(),
        Err(e) => deploy_error_response(&e),
    }
}

pub(super) async fn do_deploy(state: &AppState, project: &mut Project, tarball: &[u8]) -> anyhow::Result<u64> {
    // Unpack the uploaded artifact tarball into a staging dir on the same
    // filesystem as the deployment tree, then activate it via the shared tail.
    let staged = state.deploy_dir.join(&project.id).join(".staging-deploy");
    let _ = tokio::fs::remove_dir_all(&staged).await;
    tokio::fs::create_dir_all(&staged).await?;

    let tar = flate2::read::GzDecoder::new(tarball);
    let mut archive = tar::Archive::new(tar);
    archive.unpack(&staged)?;
    if let Err(e) = validate_routing_tables(&staged) {
        let _ = tokio::fs::remove_dir_all(&staged).await;
        return Err(e);
    }

    activate_deployment(state, project, &staged, ActivationKind::Deploy)
        .await
        .map(|a| a.version)
}

/// Recursively copy `src` into `dst` (used only when a staged dir lands on a
/// different filesystem than `deploy_dir`, so the atomic rename can't be used).
/// Symlinks are recreated as symlinks (not dereferenced) to match `tar::unpack`.
pub(super) fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let target = std::fs::read_link(&from)?;
            std::os::unix::fs::symlink(&target, &to)?;
        } else if ft.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Activate a fully-assembled artifact directory as the project's next
/// deployment version. `staged` holds the `_functions/*`, `_servers/*`, and
/// `*.json` layout; it is MOVED into `deployments/v{N}` (so it must live on the
/// same filesystem as `deploy_dir`). Shared verbatim by the artifact-upload path
/// (`do_deploy`) and the build pipeline, so both get the identical tail: server
/// symlink validation → rootfs pre-extract → storage-quota gate → server precheck → atomic
/// `live` swap → reconcile
/// domains/schedules → record history → deploy callback (boot runtime; a refusal there undoes
/// the activation) → prune.
/// Collect the distinct app-layer digests (`sha256:<hex>`) a deployment references,
/// from each `_servers/<name>.json`'s `app_digest` field (written by the layered
/// build collection). Recorded on the deployment so a future content-store GC knows
/// what each retained version pins.
pub(super) fn collect_app_layer_digests(deploy_path: &std::path::Path) -> Vec<String> {
    let servers_dir = deploy_path.join("_servers");
    let mut digests: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&servers_dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json")
                && let Ok(bytes) = std::fs::read(&path)
                && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && let Some(d) = v.get("app_digest").and_then(|d| d.as_str())
            {
                let d = d.to_string();
                if !digests.contains(&d) {
                    digests.push(d);
                }
            }
        }
    }
    digests.sort();
    digests
}

/// Keep only the most recent `MAX_DEPLOYMENTS` deployments on disk + in history.
/// Never removes the currently-live version (`keep_version`). Best-effort: a
/// failure to prune one old version is logged, not fatal to the deploy.
pub(super) fn prune_deployments(state: &AppState, project_id: &str, keep_version: u64) {
    const MAX_DEPLOYMENTS: usize = 10;

    let deployments = match state.store.list_deployments(project_id) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(project_id, error = %e, "failed to list deployments for pruning");
            return;
        }
    };
    if deployments.len() <= MAX_DEPLOYMENTS {
        return;
    }

    for old in deployments.into_iter().skip(MAX_DEPLOYMENTS) {
        if old.version == keep_version {
            continue;
        }
        let dir = state
            .deploy_dir
            .join(project_id)
            .join("deployments")
            .join(format!("v{}", old.version));
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(project_id, version = old.version, error = %e, "failed to remove old deployment dir");
            }
        }
        let _ = state.store.remove_deployment(project_id, old.version);
        info!(project_id, version = old.version, "pruned old deployment");
    }
}

#[derive(Serialize)]
struct DeploymentResponse {
    version: u64,
    created_at: u64,
    active: bool,
}

pub(super) async fn list_deployments(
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

    match state.store.list_deployments(&id) {
        Ok(list) => {
            let resp: Vec<DeploymentResponse> = list
                .into_iter()
                .map(|d| DeploymentResponse {
                    version: d.version,
                    created_at: d.created_at,
                    active: Some(d.version) == project.current_version,
                })
                .collect();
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
