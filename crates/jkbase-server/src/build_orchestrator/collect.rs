//! Collecting a finished build's output drive into the staged deployment — read without
//! mounting (debugfs; threat-model P0-3) and verified, since the build output is
//! tenant-controlled — plus the server manifest a fresh build and a reuse both write.
//!
//! Every host write out of the output drive is bounded by the target's [`WriteLimit`] (its
//! reserved collection allowance) BEFORE it is written: a dump is refused past what is left,
//! an untar is charged entry by entry, the AOT precompile runs under `RLIMIT_FSIZE`. Small
//! structured files (the layer index, the manifest, provenance) are read into memory under a
//! fixed cap and never touch the disk.

use super::assemble::{move_filtered, unpack_tar_gz_limited};
use super::host_writes::{WriteLimit, file_cost};
use super::targets::TargetSpec;
use anyhow::{Context, Result, bail, ensure};
use jkbase_common::config::{Builder, ProjectConfig};
use jkbase_control::store::TargetKind;
use jkbase_orch::build_output;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// The most a build's small JSON outputs (layer index, server manifest) may hold.
pub(super) const SMALL_JSON_MAX: usize = 1 << 20;

/// What collection placed in the staged deployment.
pub(super) struct Collected {
    /// The artifact to record in the build cache, and its files.
    pub(super) cached: (crate::build_cache::CachedArtifact, Vec<(&'static str, PathBuf)>),
    /// Host bytes the staged artifacts take: they outlive the target, so the job keeps them
    /// reserved.
    pub(super) kept_bytes: u64,
}

/// Read a successful build's artifact out of `output_img` into `staged`, every write bounded by
/// `limit` (see the module docs).
#[allow(clippy::too_many_arguments)] // one target's collection context
pub(super) async fn collect_artifact(
    output_img: &Path,
    staged: &Path,
    workspace: &Path,
    tag: &str,
    config: &ProjectConfig,
    spec: &TargetSpec,
    toolchain_lang: Option<&str>,
    agent_bin: Option<PathBuf>,
    limit: &mut WriteLimit,
) -> Result<Collected> {
    use crate::build_cache::CachedArtifact;
    match spec.kind {
        TargetKind::Function => {
            let dest = staged.join("_functions").join(format!("{}.wasm", spec.name));
            if !build_output::dump_file(output_img, "/function.wasm", &dest, limit.file_cap())? {
                bail!("function build produced no /function.wasm artifact");
            }
            limit.charge(file_cost(std::fs::metadata(&dest)?.len()), "the function's .wasm")?;
            // Best-effort AOT precompile to a sibling `.cwasm`, moving the (multi-second, for
            // the big JS engine) component compile off the runtime VM's boot/wake path to here.
            // Non-fatal: the agent falls back to compiling the `.wasm` if the `.cwasm` is absent
            // or CPU/version-incompatible.
            let cwasm = dest.with_extension("cwasm");
            if let Some(agent_bin) = agent_bin {
                let (wasm, out, cap) = (dest.clone(), cwasm.clone(), limit.file_cap());
                let _ = tokio::task::spawn_blocking(move || {
                    precompile_function(&agent_bin, &wasm, &out, cap)
                })
                .await;
            }
            let mut files = vec![("function.wasm", dest)];
            if cwasm.is_file() {
                let len = std::fs::metadata(&cwasm)?.len();
                match limit.charge(file_cost(len), "the precompiled function") {
                    Ok(()) => files.push(("function.cwasm", cwasm)),
                    Err(e) => {
                        warn!(error = %e, "dropping the precompiled function (non-fatal; compiles at boot)");
                        let _ = std::fs::remove_file(&cwasm);
                    }
                }
            }
            Ok(Collected {
                cached: (CachedArtifact::Function, files),
                kept_bytes: limit.charged(),
            })
        }
        TargetKind::Server => {
            let built =
                collect_layered_server(output_img, staged, config, spec, toolchain_lang, limit)?;
            let blob = staged.join("_layers").join(&built.app_file);
            Ok(Collected {
                cached: (
                    CachedArtifact::Server {
                        app_file: built.app_file,
                        app_digest: built.app_digest,
                        cmd: built.manifest.cmd,
                        env: built.manifest.env,
                        working_dir: built.manifest.working_dir,
                        resolved_language: toolchain_lang.map(str::to_string),
                    },
                    vec![("app.erofs", blob)],
                ),
                kept_bytes: limit.charged(),
            })
        }
        TargetKind::Static => {
            let (tarball, tar_bytes) =
                collect_static_site(output_img, staged, workspace, tag, config, spec, limit)?;
            Ok(Collected {
                cached: (CachedArtifact::Static, vec![("static.tar.gz", tarball)]),
                // The tarball is a workspace temporary (recorded in the build cache by hard
                // link, then deleted with the target's scratch); the untarred tree is kept.
                kept_bytes: limit.charged() - tar_bytes,
            })
        }
    }
}

/// Build-derived server manifest fields (the `cmd`/`env`/`working_dir` half of a
/// `ServerManifest`); jkbase.toml supplies the authoritative `port`/`health_check`
/// /`volumes` via [`jkbase_common::config::ServerConfig::manifest_value`].
#[derive(serde::Deserialize)]
pub(super) struct BuiltServerManifest {
    #[serde(default)]
    pub(super) cmd: Vec<String>,
    #[serde(default)]
    pub(super) env: HashMap<String, String>,
    #[serde(default = "root_dir")]
    pub(super) working_dir: String,
}

fn root_dir() -> String {
    "/".to_string()
}

impl Default for BuiltServerManifest {
    fn default() -> Self {
        Self {
            cmd: Vec::new(),
            env: HashMap::new(),
            working_dir: "/".to_string(),
        }
    }
}

/// Run `jkbase-agent --precompile <wasm> <cwasm>` (host-side; the agent is a musl static
/// binary). Best-effort: on any failure the `.cwasm` is removed and the runtime compiles
/// the `.wasm` at boot, so functions still work — this only trades a slow first boot for a
/// slower deploy.
///
/// The module is compiled from guest-chosen code, so its size is too: the child runs under
/// `RLIMIT_FSIZE = max_bytes`, and a module that would be larger fails (SIGXFSZ) and is
/// removed, having written at most `max_bytes`.
pub(super) fn precompile_function(agent_bin: &Path, wasm: &Path, cwasm: &Path, max_bytes: u64) {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(agent_bin);
    cmd.arg("--precompile").arg(wasm).arg(cwasm);
    // SAFETY: the closure runs in the forked child before exec and only calls setrlimit,
    // which is async-signal-safe; it allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            let lim = libc::rlimit {
                rlim_cur: max_bytes,
                rlim_max: max_bytes,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    match cmd.output() {
        Ok(out) if out.status.success() => {
            info!(wasm = %wasm.display(), "precompiled function → .cwasm");
        }
        Ok(out) => {
            warn!(
                wasm = %wasm.display(),
                stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                "function precompile failed (non-fatal; compiles at boot)"
            );
            let _ = std::fs::remove_file(cwasm);
        }
        Err(e) => {
            warn!(wasm = %wasm.display(), error = %e, "could not run agent --precompile (non-fatal)");
            let _ = std::fs::remove_file(cwasm);
        }
    }
}

/// Collect a layered server build: read `/layers/index.json`, dump + sha256-verify
/// the (untrusted) app erofs layer into the deployment's `_layers/`, and write the
/// server manifest augmented with the layer refs the host deploy path needs
/// (`app_layer` filename + `runtime` language). The shared base/runtime layers are
/// injected host-side by digest, not carried in the tenant's build output.
pub(super) fn collect_layered_server(
    output_img: &Path,
    staged: &Path,
    config: &ProjectConfig,
    spec: &TargetSpec,
    // The language the host resolved for this target (explicit jkbase.toml hint or
    // the cheap source sniff) — keys the shared runtime layer the app stacks on.
    resolved_language: Option<&str>,
    limit: &mut WriteLimit,
) -> Result<CollectedServer> {
    // Read the layered index the in-VM exporter wrote (in memory, capped).
    let Some(index) = build_output::read_whole(output_img, jkbuild_types::out::INDEX, SMALL_JSON_MAX)?
    else {
        bail!(
            "server build produced no {} (expected a layered export)",
            jkbuild_types::out::INDEX
        );
    };
    let index: jkbuild_types::Index =
        serde_json::from_slice(&index).context("parse layers/index.json from the build output")?;

    // The buildpack emits exactly one app layer (base/runtime are host-injected).
    let app = index
        .layers
        .iter()
        .find(|l| l.role == jkbuild_types::LayerRole::App)
        .ok_or_else(|| anyhow::anyhow!("layered build has no app layer in index.json"))?;
    ensure!(
        app.media == "erofs",
        "unexpected app layer media {:?}",
        app.media
    );

    // The blob filename becomes a dest path — it is fully attacker-controlled, so
    // bound it to `sha256-<64hex>.erofs` (no separators, no traversal).
    let file = app.file.clone();
    ensure!(
        is_safe_blob_filename(&file),
        "unsafe app layer filename {file:?}"
    );

    let layers_dir = staged.join("_layers");
    std::fs::create_dir_all(&layers_dir)?;
    let blob_dest = layers_dir.join(&file);
    let blob_path = format!("/layers/{file}");
    if !build_output::dump_file(output_img, &blob_path, &blob_dest, limit.file_cap())? {
        bail!("layered build missing blob {file} referenced by index.json");
    }
    limit.charge(file_cost(std::fs::metadata(&blob_dest)?.len()), "the app layer")?;

    // sha256-verify the dumped blob against the index digest (all tenants untrusted).
    let want = app.digest.strip_prefix("sha256:").unwrap_or(&app.digest);
    let got = sha256_hex(&blob_dest)?;
    ensure!(
        got.eq_ignore_ascii_case(want),
        "app layer digest mismatch: index {want}, dumped blob {got}"
    );

    let built = read_built_manifest(output_img)?;
    write_server_manifest(staged, config, spec, &file, &app.digest, &built, resolved_language)?;
    // Host-written, from a manifest capped at SMALL_JSON_MAX: bounded, charged as written.
    let written = staged.join("_servers").join(format!("{}.json", spec.name));
    limit.charge(file_cost(std::fs::metadata(&written)?.len()), "the server manifest")?;
    Ok(CollectedServer {
        app_file: file,
        app_digest: app.digest.clone(),
        manifest: built,
    })
}

/// A collected layered server's build-derived half — what a build-cache reuse replays.
pub(super) struct CollectedServer {
    pub(super) app_file: String,
    pub(super) app_digest: String,
    pub(super) manifest: BuiltServerManifest,
}

/// Write `_servers/<name>.json`: the build-derived cmd/env/working_dir overlaid with the
/// CURRENT jkbase.toml port/health_check/volumes/command, augmented with the app layer refs
/// and the runtime. Shared by a fresh build's collection and a build-cache reuse, so a reused
/// server gets exactly the manifest its build would have produced under today's config.
pub(super) fn write_server_manifest(
    staged: &Path,
    config: &ProjectConfig,
    spec: &TargetSpec,
    file: &str,
    app_digest: &str,
    built: &BuiltServerManifest,
    resolved_language: Option<&str>,
) -> Result<()> {
    let server_cfg = config
        .servers
        .get(&spec.name)
        .ok_or_else(|| anyhow::anyhow!("server '{}' missing from config", spec.name))?;
    // The jkbase.toml `command` override wins over the buildpack-derived start; the
    // override also covers apps where no start is auto-derivable (the buildpack now
    // leaves an empty cmd rather than failing). If there is NO command from either
    // source, fail here — clearly — rather than ship a server that can't launch.
    let cmd = server_cfg.command.clone().unwrap_or_else(|| built.cmd.clone());
    if cmd.is_empty() {
        bail!(
            "server '{0}' has no start command: add a `start` script to its package.json, \
             a server entrypoint (server.ts/index.ts), or `command = [\"...\"]` under [servers.{0}]",
            spec.name
        );
    }
    let mut manifest = server_cfg.manifest_value(cmd, built.env.clone(), &built.working_dir);
    if let Some(obj) = manifest.as_object_mut() {
        obj.insert("app_layer".to_string(), serde_json::Value::String(file.to_string()));
        obj.insert(
            "app_digest".to_string(),
            serde_json::Value::String(app_digest.to_string()),
        );
        // A dockerfile build is a single self-contained image layer — mark it so the
        // host layer plan runs it standalone (no base/runtime stack) and the agent
        // honours the image's own env. Otherwise it's a language runtime layer keyed
        // by the RESOLVED language (not the raw jkbase.toml hint, which is usually
        // absent for an auto-detected node/rust app — that would mis-stamp it "bun"
        // and the layer plan would attach the bun runtime under a node/rust binary).
        let runtime = if spec.builder == Builder::Dockerfile {
            crate::layer_plan::IMAGE_SELF_RUNTIME.to_string()
        } else {
            // Filter empties so a `language = ""` in jkbase.toml can't stamp an empty
            // runtime (which would fail compute_layer_plan with "no platform runtime
            // layer for language ''").
            let r = resolved_language
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .or_else(|| spec.language.clone().filter(|l| !l.is_empty()))
                .unwrap_or_else(|| "bun".to_string());
            // `image/self` is a RESERVED host-only sentinel set solely by the Dockerfile
            // branch above; it marks a self-contained single-layer rootfs that bypasses the
            // shared base/runtime + dm-verity stack. A tenant must not be able to forge it
            // via a jkbase.toml `language = "image/self"` hint (untrusted input → reserved
            // control value). Reject it here; legitimate languages are never this string.
            if r == crate::layer_plan::IMAGE_SELF_RUNTIME {
                anyhow::bail!(
                    "invalid language '{}' for server '{}': reserved platform value",
                    r,
                    spec.name
                );
            }
            r
        };
        obj.insert("runtime".to_string(), serde_json::Value::String(runtime));
    }
    let json = serde_json::to_string_pretty(&manifest)?;
    std::fs::write(
        staged.join("_servers").join(format!("{}.json", spec.name)),
        json,
    )?;
    Ok(())
}

/// Collect a static build target: dump the build VM's plain `/static.tar.gz`
/// (trunk's `dist/`, etc.), untar it in a scratch dir, then copy the tree into the
/// staged SITE location — the same place `assemble_sites` copies committed static
/// content. A built site thus replaces "commit your pre-built dist/" with "the
/// platform builds it server-side", with no other change to the serving path.
///
/// Destination mirrors `assemble_sites`: the staged ROOT for the single default
/// site (guarded against `_`-prefixed clobbers, review B-1), or `_site_<name>/` for
/// a named site in a multi-site deploy. The copy reuses the SAME guard as committed
/// content, so a built tree gets no extra trust.
/// Returns the dumped tarball (a workspace temporary) and the bytes it was charged.
pub(super) fn collect_static_site(
    output_img: &Path,
    staged: &Path,
    workspace: &Path,
    tag: &str,
    config: &ProjectConfig,
    spec: &TargetSpec,
    limit: &mut WriteLimit,
) -> Result<(PathBuf, u64)> {
    // 1. Dump the plain tarball the lifecycle's static path wrote. It stays in the (throwaway)
    //    workspace so the build cache can record it.
    let tar_tmp = workspace.join(format!("{tag}.static.tar.gz"));
    let tarball = jkbuild_types::out::STATIC_TARBALL;
    if !build_output::dump_file(output_img, tarball, &tar_tmp, limit.file_cap())? {
        bail!("static build produced no {tarball} (expected a flat static export)");
    }
    let tar_bytes = file_cost(std::fs::metadata(&tar_tmp)?.len());
    limit.charge(tar_bytes, "the built site's tarball")?;
    install_static_tarball(&tar_tmp, staged, workspace, tag, config, spec, limit)?;
    Ok((tar_tmp, tar_bytes))
}

/// Unpack a built site's flat tarball into its staged site slot (a fresh build's dump, or a
/// build-cache reuse), every entry charged to `limit` before it is written (a gzip expands
/// without bound otherwise). The tree is untarred once and MOVED into place, never copied.
pub(super) fn install_static_tarball(
    tar_tmp: &Path,
    staged: &Path,
    workspace: &Path,
    tag: &str,
    config: &ProjectConfig,
    spec: &TargetSpec,
    limit: &mut WriteLimit,
) -> Result<()> {
    // 2. Untar into a scratch dir (tar-rs refuses `..`/absolute escapes; the
    //    hostile-code boundary remains the build VM, this is defense-in-depth). Streamed: the
    //    tarball is never read into memory whole.
    let extract = workspace.join(format!("{tag}.static-tree"));
    let _ = std::fs::remove_dir_all(&extract);
    std::fs::create_dir_all(&extract)?;
    let tar = std::fs::File::open(tar_tmp)
        .with_context(|| format!("open dumped static tarball {}", tar_tmp.display()))?;
    let unpacked = unpack_tar_gz_limited(std::io::BufReader::new(tar), &extract, limit)
        .context("unpack built static tarball");
    if let Err(e) = unpacked {
        let _ = std::fs::remove_dir_all(&extract);
        return Err(e);
    }

    // 3. Resolve the staged site destination, mirroring assemble_sites' placement.
    //    A built site is named after its `[sites.<name>]` (the Static target name); a
    //    single default site lands at the staged root.
    let placed = if config.is_multi_site() {
        // Named site → its own `_site_<name>/` prefix (no top-level guard needed —
        // the whole subtree is namespaced and the agent serves it under the prefix).
        let dest = staged.join(format!("_site_{}", spec.name));
        let _ = std::fs::remove_dir_all(&dest);
        move_filtered(&extract, &dest, false)
    } else {
        // Single default site → the staged ROOT alongside the host's `_`-prefixed
        // control artifacts; guard against a built tree clobbering them (review B-1).
        move_filtered(&extract, staged, true)
    };
    let _ = std::fs::remove_dir_all(&extract);
    placed
}

/// A content-addressed erofs blob filename: `sha256-<64hex>.erofs`, no separators.
pub(super) fn is_safe_blob_filename(f: &str) -> bool {
    const PRE: &str = "sha256-";
    const SUF: &str = ".erofs";
    f.len() == PRE.len() + 64 + SUF.len()
        && f.starts_with(PRE)
        && f.ends_with(SUF)
        && f[PRE.len()..f.len() - SUF.len()]
            .chars()
            .all(|c| c.is_ascii_hexdigit())
}

pub(super) fn sha256_hex(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut f, &mut hasher).with_context(|| format!("hash {}", path.display()))?;
    let out = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    Ok(s)
}

/// Read the build-derived `/manifest.json` (server targets; in memory, capped), or defaults if
/// absent.
fn read_built_manifest(output_img: &Path) -> Result<BuiltServerManifest> {
    match build_output::read_whole(output_img, "/manifest.json", SMALL_JSON_MAX)? {
        Some(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
        None => Ok(BuiltServerManifest::default()),
    }
}
