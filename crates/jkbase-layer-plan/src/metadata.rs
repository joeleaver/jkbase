//! The per-project metadata image: the deployment's manifests, static sites, functions and
//! the `_layers.json` device map baked into a read-only ext4 (no mount, no root — P0-3), with
//! secrets injected into the staged copy, never the deployment tree.

use super::{ImageContent, LayerPlan, StorageBinding, is_real, read_regular};
use anyhow::{Context, Result, ensure};
use jkbase_common::config::{DbReachFacts, L4Facts, PlatformEgress};
use jkbase_common::layers::RuntimeLayers;
use jkbase_common::metadata_image::HEADROOM_MIB;
use jkbase_orch::build_image::build_ro_ext4_from_dir;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Host-only file embedded in the metadata image holding the ordered erofs layer
/// host paths (`layer_paths`) the cold-boot fallback must attach, in the SAME order
/// as the image's `_layers.json` device map. Embedded INSIDE the image (not an
/// external sibling) so the single image rename publishes it ATOMICALLY with the
/// device map — two separate files can't be published atomically, so a sibling
/// sidecar could desync (image present, paths missing → silent device mismatch).
/// The agent never reads it (it's a host concern); a static-serve guard keeps it,
/// and the other `_`-prefixed control files, off the public surface.
pub(super) const LAYER_PATHS_FILE: &str = "_layerpaths.json";

/// Read the `layer_paths` embedded in a metadata image via debugfs (no mount —
/// P0-3), or an empty vec when absent (legacy flat image / static-only project).
/// Swallows extraction errors as empty — callers that must distinguish a genuine
/// failure from "no layers" (e.g. the boot-time baselayers GC, which has to fail
/// safe) use [`try_read_layer_paths`].
pub fn read_layer_paths(metadata_image: &Path) -> Vec<PathBuf> {
    try_read_layer_paths(metadata_image).unwrap_or_default()
}

/// Like [`read_layer_paths`] but returns `Err` on a genuine extraction/parse
/// failure, distinct from `Ok(empty)` for an absent image / no-layers project. The
/// boot-time baselayers GC relies on this distinction: an unreadable layer map must
/// NOT be treated as "references nothing" (that could reap a blob still in use).
pub fn try_read_layer_paths(metadata_image: &Path) -> Result<Vec<PathBuf>> {
    if !metadata_image.exists() {
        return Ok(Vec::new());
    }
    // Unique temp dest so two reads can't race on the same path.
    let dest = metadata_image.with_extension(format!(
        "layerpaths.{}.{}.tmp",
        std::process::id(),
        BUILD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&dest);
    // Remove the dump on EVERY return path (incl. the read/parse `?` below).
    let _cleanup = TempCleanup(vec![dest.clone()]);
    let found = jkbase_orch::build_output::dump_file(
        metadata_image,
        &format!("/{LAYER_PATHS_FILE}"),
        &dest,
        LAYER_PATHS_MAX,
        jkbase_orch::host_io::IoClass::Service,
    )
    .with_context(|| {
        format!(
            "extract {LAYER_PATHS_FILE} from {}",
            metadata_image.display()
        )
    })?;
    if !found {
        return Ok(Vec::new());
    }
    let bytes =
        std::fs::read(&dest).with_context(|| format!("read extracted {}", dest.display()))?;
    let v: Vec<String> = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse {LAYER_PATHS_FILE} from {}", metadata_image.display()))?;
    Ok(v.into_iter().map(PathBuf::from).collect())
}

/// The most the host-written layer-path list may hold; more is a corrupt image (an error, so
/// the GC fails safe).
const LAYER_PATHS_MAX: u64 = 16 << 20;

/// Monotonic suffix so concurrent / orphaned builds use distinct temp paths.
pub(super) static BUILD_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Best-effort cleanup of temp build artifacts on every return path.
pub(super) struct TempCleanup(pub(super) Vec<PathBuf>);
impl Drop for TempCleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_dir_all(p);
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Build the per-project metadata image: the deployment tree (manifests, routes,
/// sites, functions) **minus the erofs blobs** (those attach as drives), plus the
/// host-written `_layers.json` device map AND the host-only `_layerpaths.json`
/// attach order. Read-only ext4, built mount-free (`mkfs.ext4 -d`, P0-3). Built into
/// UNIQUE temp paths and published by a SINGLE atomic rename, so a concurrent or
/// orphaned build can never leave a half-written or stage-colliding image, and the
/// device map + attach order are always published together (no desync window).
///
/// The ergonomic default ([`ImageContent::All`]) call shape, exercised by the build-path tests;
/// the production deploy path always names an explicit [`ImageContent`], so the bin target sees no
/// non-test caller.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn build_metadata_image(
    deployment_dir: &Path,
    plan: &LayerPlan,
    secrets: &BTreeMap<String, String>,
    platform: &PlatformEgress,
    binding: Option<&StorageBinding>,
    db_reach: Option<&DbReachFacts>,
    l4_facts: Option<&L4Facts>,
    out: &Path,
) -> Result<()> {
    build_metadata_image_with(
        deployment_dir,
        plan,
        secrets,
        platform,
        binding,
        db_reach,
        l4_facts,
        out,
        ImageContent::All,
    )
}

/// [`build_metadata_image`] restricted to `content` (P2). For a dedicated project this is called
/// twice per deploy — `AppNoDb` for the app VM's image and `DbOnly` for the DB VM's — both from
/// the one canonical live tree. `db_reach` is orthogonal to `content`: the app VM of a dedicated
/// project is `AppNoDb` (no `_database.json`) yet still receives `_db_reach.json` so it can reach
/// its sibling DB VM.
#[allow(clippy::too_many_arguments)]
pub fn build_metadata_image_with(
    deployment_dir: &Path,
    plan: &LayerPlan,
    secrets: &BTreeMap<String, String>,
    platform: &PlatformEgress,
    binding: Option<&StorageBinding>,
    db_reach: Option<&DbReachFacts>,
    l4_facts: Option<&L4Facts>,
    out: &Path,
    content: ImageContent,
) -> Result<()> {
    let parent = out.parent().unwrap_or_else(|| Path::new("."));
    let base = out
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("metadata.ext4");
    let uniq = format!(
        "{base}.{}.{}",
        std::process::id(),
        BUILD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let stage = parent.join(format!("{uniq}.stage"));
    let tmp_img = parent.join(format!("{uniq}.tmp"));
    // Removed on every return (success or error) — no leaked .stage / .tmp.
    let _cleanup = TempCleanup(vec![stage.clone(), tmp_img.clone()]);

    std::fs::create_dir_all(&stage)?;
    // Stage the deployment tree (minus the erofs blobs under `_layers/`, which attach as drives),
    // restricted to `content`: the whole tree for an app VM, or only the DB inputs for a DB VM.
    stage_deployment_tree(deployment_dir, &stage, content)?;

    // Inject the project's runtime secrets into each layered server's env — in the
    // PER-VM metadata image ONLY (the on-disk deployment artifact stays secret-free).
    // This image is rebuilt on deploy; wake/restore reuse the existing image, so the
    // injected secrets are as of the last deploy. The `_servers/*.json` files are
    // never static-servable (the agent's serve_dir fallthrough blocks `_`-prefixed
    // entries), and the agent applies PORT/HOME/HOSTNAME/PATH authoritatively, so a
    // secret can never reach those reserved vars.
    if !secrets.is_empty() {
        inject_secrets(&stage.join("_servers"), secrets)
            .context("inject project secrets into server manifests")?;
    }
    // Function sidecars always get a pass when there are secrets OR a binding credential to
    // write (the own-bucket credential must land even for a secret-less project).
    if !secrets.is_empty() || binding.is_some() {
        inject_function_secrets(&stage.join("_functions"), secrets, binding)
            .context("inject project secrets + binding into function sidecars")?;
    }

    // Bake the device map the agent reads at boot...
    write_fresh(
        &stage.join(RuntimeLayers::FILE),
        &serde_json::to_vec_pretty(&plan.runtime_layers)?,
    )?;
    // ...and the host-only attach order (read back at wake via debugfs), so both are
    // published atomically by the single image rename below.
    let paths: Vec<String> = plan
        .layer_paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    write_fresh(
        &stage.join(LAYER_PATHS_FILE),
        &serde_json::to_vec_pretty(&paths)?,
    )?;

    // Host-asserted platform egress facts (`_platform.json`): the OWN object-store host
    // (Zone 1) + the platform's own public IP set (Zone 2 deny). Written LAST, into the
    // per-VM image only — overriding any same-named file a tenant might have smuggled into
    // their source tree, so this region is genuinely host-authored and tenant-unforgeable
    // (P0-EGRESS-OWN-HOST-ASSERTED). NEVER `jkbase.toml`-derived.
    write_fresh(
        &stage.join(PlatformEgress::FILE),
        &serde_json::to_vec_pretty(platform)?,
    )?;

    // Host-authored reach-plane facts (`_db_reach.json`): the per-deploy splice secret,
    // present only for a project with a managed DB. Written LAST (same reasoning as
    // `_platform.json`) so it's tenant-unforgeable, and into the per-VM image only.
    if let Some(reach) = db_reach {
        write_fresh(
            &stage.join(DbReachFacts::FILE),
            &serde_json::to_vec_pretty(reach)?,
        )?;
    }

    // Host-authored L4 ingress facts (`_l4.json`): the per-port agent-transit + guest
    // loopback ports for the agent's land-forward. Written LAST (same reasoning as
    // `_db_reach.json`) so it's tenant-unforgeable, and only for a project with `[l4.*]`.
    if let Some(l4) = l4_facts {
        write_fresh(&stage.join(L4Facts::FILE), &serde_json::to_vec_pretty(l4)?)?;
    }

    let class = jkbase_orch::host_io::IoClass::Service;
    build_ro_ext4_from_dir(&stage, &tmp_img, HEADROOM_MIB, class)
        .with_context(|| format!("mkfs metadata image for {}", out.display()))?;

    // Publish atomically: one rename of the finished image (with both control files
    // already inside it).
    std::fs::rename(&tmp_img, out)
        .with_context(|| format!("publish metadata image {}", out.display()))?;
    Ok(())
}

/// Write `bytes` as a NEW file at `path`, replacing whatever is staged there without following
/// it (`O_CREAT|O_EXCL` never follows a symlink, so a racing re-plant fails instead).
pub(super) fn write_fresh(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_dir() => std::fs::remove_dir_all(path)?,
        Ok(_) => std::fs::remove_file(path)?,
        Err(_) => {}
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .with_context(|| format!("write {}", path.display()))
}

/// Stage the deployment tree into the metadata-image build dir, restricted to `content`. The
/// erofs blobs under `_layers/` are always excluded (they attach as drives). For a DB-only image
/// we copy ONLY the DB inputs — no tenant servers/routes/sites/functions, and none of a large
/// site's static content — so the DB image stays lean and the agent has no app server to start.
/// For an app-VM image we copy the whole tree, then (when the DB lives elsewhere) drop the DB
/// inputs so the app agent can't act on a `_database.json` and co-locate a second rhypedb.
fn stage_deployment_tree(deployment_dir: &Path, stage: &Path, content: ImageContent) -> Result<()> {
    match content {
        ImageContent::DbOnly => {
            let db_json = deployment_dir.join("_database.json");
            if let Some(bytes) = read_regular(&db_json).context("stage _database.json for DB VM")? {
                write_fresh(&stage.join("_database.json"), &bytes)?;
            }
            // `copy_dir_except` copies link-for-link below the root; the root itself must be a
            // real dir, or `read_dir` would follow it and copy a foreign tree into this image.
            let db_dir = deployment_dir.join("_database");
            if std::fs::symlink_metadata(&db_dir).is_ok_and(|m| m.file_type().is_symlink()) {
                anyhow::bail!("_database is a symlink — refusing to stage it");
            }
            if is_real(&db_dir, true) {
                copy_dir_except(&db_dir, &stage.join("_database"), "")
                    .context("stage _database/ for DB VM")?;
            }
        }
        ImageContent::All | ImageContent::AppNoDb => {
            copy_dir_except(deployment_dir, stage, "_layers")
                .with_context(|| format!("stage metadata from {}", deployment_dir.display()))?;
            if !content.includes_db() {
                let _ = std::fs::remove_file(stage.join("_database.json"));
                let _ = std::fs::remove_dir_all(stage.join("_database"));
            }
        }
    }
    Ok(())
}

/// Recursively copy `src` → `dst`, skipping a top-level entry named `skip_top`.
fn copy_dir_except(src: &Path, dst: &Path, skip_top: &str) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        if entry.file_name() == std::ffi::OsStr::new(skip_top) {
            continue;
        }
        copy_entry(&entry.path(), &dst.join(entry.file_name()))?;
    }
    Ok(())
}

fn copy_entry(from: &Path, to: &Path) -> Result<()> {
    let ft = std::fs::symlink_metadata(from)?.file_type();
    if ft.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_entry(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if ft.is_symlink() {
        let target = std::fs::read_link(from)?;
        let _ = std::fs::remove_file(to);
        std::os::unix::fs::symlink(target, to)?;
    } else {
        std::fs::copy(from, to)?;
    }
    Ok(())
}

/// Env vars the platform sets authoritatively per server (see the agent's
/// `apply_server_env`). A project secret must never override these — `PORT` would
/// break routing, `PATH`/`HOME`/`HOSTNAME` the runtime — so they are filtered out at
/// injection (defense-in-depth; the agent also re-applies them last).
const RESERVED_ENV: &[&str] = &["PORT", "HOME", "HOSTNAME", "PATH"];

/// Merge project `secrets` into every `_servers/*.json` manifest's `env`, in place on
/// the staged copy. Secrets override build-time env (e.g. `NODE_ENV`) on conflict;
/// reserved platform keys are skipped. A manifest lacking an `env` object gets one.
fn inject_secrets(servers_dir: &Path, secrets: &BTreeMap<String, String>) -> Result<()> {
    if !is_real(servers_dir, true) {
        ensure!(
            !std::fs::symlink_metadata(servers_dir).is_ok_and(|m| m.file_type().is_symlink()),
            "_servers is a symlink — refusing to inject secrets through it"
        );
        return Ok(());
    }
    for entry in std::fs::read_dir(servers_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(bytes) = read_regular(&path)? else {
            continue;
        };
        let mut manifest: serde_json::Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse server manifest {}", path.display()))?;
        let Some(obj) = manifest.as_object_mut() else {
            continue;
        };
        let env = obj.entry("env").or_insert_with(|| serde_json::json!({}));
        let Some(env) = env.as_object_mut() else {
            continue;
        };
        for (k, v) in secrets {
            // Skip reserved platform keys, and any key/value that would make the
            // agent's `Command::env` fail at spawn (a NUL anywhere, or an empty key /
            // a key containing '='). A bad secret must degrade to "that one var is
            // dropped", never abort the VM's server startup (which is shared by every
            // server in the project). The set_secret API also rejects these, but this
            // is the load-bearing guard for already-stored or future inputs.
            if RESERVED_ENV.contains(&k.as_str())
                || k.is_empty()
                || k.contains(['=', '\0', '\n', '\r'])
                || v.contains('\0')
            {
                continue;
            }
            env.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        write_fresh(&path, &serde_json::to_vec_pretty(&manifest)?)?;
    }
    Ok(())
}

/// Merge project `secrets` into each function's `_functions/{name}.json` sidecar `env`
/// (creating the sidecar if absent), for the agent's function runtime to expose to the
/// component (and wasip1) as WASI env. Like [`inject_secrets`], this writes into the
/// PER-VM metadata image staging ONLY — the on-disk artifact stays secret-free, and
/// `_functions/*.json` is never static-servable (the agent blocks `_`-prefixed entries).
///
/// Functions have no platform-reserved env (the runtime hands the component a clean env),
/// so unlike the server path there is no reserved-key filter — but the same structural
/// guards apply: a key/value that would break `WasiCtxBuilder::env` (empty key, `=` in the
/// key, or a NUL) is dropped so one bad secret never fails the whole function load.
fn inject_function_secrets(
    functions_dir: &Path,
    secrets: &BTreeMap<String, String>,
    binding: Option<&StorageBinding>,
) -> Result<()> {
    if !is_real(functions_dir, true) {
        ensure!(
            !std::fs::symlink_metadata(functions_dir).is_ok_and(|m| m.file_type().is_symlink()),
            "_functions is a symlink — refusing to inject secrets through it"
        );
        return Ok(());
    }
    for entry in std::fs::read_dir(functions_dir)? {
        let wasm = entry?.path();
        if wasm.extension().and_then(|e| e.to_str()) != Some("wasm") {
            continue;
        }
        let sidecar = wasm.with_extension("json");
        let mut manifest: serde_json::Value = match read_regular(&sidecar)? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parse function sidecar {}", sidecar.display()))?,
            None => serde_json::json!({}),
        };
        let Some(obj) = manifest.as_object_mut() else {
            continue;
        };
        {
            let env = obj.entry("env").or_insert_with(|| serde_json::json!({}));
            let Some(env) = env.as_object_mut() else {
                continue;
            };
            for (k, v) in secrets {
                // A key with `=`/NUL/newline, or a NUL in the value, would break
                // `WasiCtxBuilder::env`; drop just that var rather than fail the whole load.
                if k.is_empty() || k.contains(['=', '\0', '\n', '\r']) || v.contains('\0') {
                    continue;
                }
                env.insert(k.clone(), serde_json::Value::String(v.clone()));
            }
        }
        // The own-bucket binding credential rides a RESERVED top-level field, NOT `env`
        // (P0-OBJ-RESERVED-CHANNEL): no namespace overlap with tenant secrets, and never
        // exposed to the guest's process.env (the agent reads it host-side, P0-OBJ-NOKEY).
        // Written last so it always wins over anything in the (now host-guarded) sidecar.
        if let Some(b) = binding {
            obj.insert(
                "storage_credential".to_string(),
                serde_json::json!({
                    "access_key_id": b.access_key_id,
                    "secret_key": b.secret_key,
                }),
            );
        } else {
            // No binding this deploy → ensure no stale credential lingers in the sidecar.
            obj.remove("storage_credential");
        }
        write_fresh(&sidecar, &serde_json::to_vec_pretty(&manifest)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
