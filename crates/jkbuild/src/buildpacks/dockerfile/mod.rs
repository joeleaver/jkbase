//! The Dockerfile buildpack — the gated "bring your own Dockerfile" escape hatch.
//!
//! Unlike the language buildpacks (which emit a THIN app layer composed over the
//! shared Wolfi base + a platform runtime layer), this buildpack builds a
//! user-authored Dockerfile *server-side* with `buildah` and emits ONE
//! self-contained `App` layer that is the whole merged image rootfs. The runtime
//! runs it in single-layer "image/self" mode (no base/runtime stacking) — see
//! `jkbase-server::layer_plan`.
//!
//! Phase split, dictated by the host-enforced network seal:
//! - [`fetch`](DockerfileBuildpack::fetch) runs the ENTIRE `buildah build`
//!   (`FROM` pull + every `RUN`) while the network is up, through the egress
//!   proxy. A Dockerfile build is monolithic — it cannot be decomposed into our
//!   fetch/compile phases — so the whole thing lives in the network-up window and
//!   the host seals afterwards (P0-3: the export/unpack is offline + the host
//!   never parses the image; `mkfs.erofs` runs in-VM and the host reads the blob
//!   back via debugfs + sha256).
//! - [`compile`](DockerfileBuildpack::compile) is offline: `buildah mount` yields
//!   the already-flattened rootfs (buildah applies whiteouts/opaque dirs itself —
//!   we never hand-roll an OCI layer parser) and `buildah inspect` yields the OCI
//!   image config, which [`oci_config_to_launch`] translates into the launch
//!   command/env/working_dir.
//!
//! The container store is the target's persistent layer cache when the cache drive is
//! mounted (design §6), kept and garbage-collected by [`storage`]; else it is on scratch.
//!
//! `buildah`/`crun` are baked into the dockerfile toolchain image and run as root
//! inside the build VM (the VM is the security boundary — CNB's untrusted-builder
//! mode is not our boundary). The orchestration shells out and is exercised
//! on-box; the OCI-config translation is pure and unit-tested.

use crate::buildpack::{
    BuildContext, BuildOutput, Buildpack, Decision, DetectContext, Layer, LayerTypes, Process,
};
use anyhow::{Context, Result};
use buildah::Buildah;
use jkbuild_types::LayerRole;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

mod buildah;
mod expand;
mod parse;
mod scan;
mod steps;
mod storage;
mod supervise;
mod two_phase;

/// Image tag built into the in-VM container store, then mounted/inspected.
const IMAGE_TAG: &str = "jkbuild-app:latest";
/// Working-container name created from the built image in `compile`.
const WORK_CTR: &str = "jkbuild-ctr";

pub struct DockerfileBuildpack;

impl Buildpack for DockerfileBuildpack {
    fn id(&self) -> &'static str {
        "jkbase/dockerfile"
    }

    fn detect(&self, ctx: &DetectContext) -> Decision {
        // An explicit `builder = "dockerfile"` is authoritative.
        if ctx.builder_hint == Some("dockerfile") {
            return Decision::pass(100);
        }
        // In auto mode, a lone Dockerfile is a low-confidence fallback: a real
        // language buildpack (higher confidence) wins when both are present, so a
        // Node app that happens to ship a Dockerfile still gets the buildpack.
        if ctx.app_dir.join("Dockerfile").exists() {
            return Decision::pass(15);
        }
        Decision::Fail
    }

    fn fetch(&self, ctx: &mut BuildContext) -> Result<()> {
        // Single-phase: the whole build runs network-up (FROM pull + every RUN). Two-phase:
        // only the fetch stage does (`two_phase`). The container store is the persistent
        // layer cache when the cache drive is mounted, else scratch (`storage`).
        let dockerfile_abs = dockerfile_path(ctx)?;
        let text = std::fs::read_to_string(&dockerfile_abs)
            .with_context(|| format!("reading {}", dockerfile_abs.display()))?;
        let instructions = parse::parse(&text);
        let file = scan::Dockerfile::new(&instructions, parse::escape_char(&text))?;
        // In every mode: a remote ADD can never be reused offline (spike S1).
        file.reject_remote_add()?;
        let mut store = storage::open_for_fetch(ctx);
        let built = match ctx.fetch_stage.as_deref() {
            Some(stage) => two_phase::fetch(&mut store, ctx, &file, stage, &dockerfile_abs),
            None => storage::build_with_recovery(&mut store, ctx, |buildah| {
                let mut cmd = build_command(
                    buildah,
                    &dockerfile_abs,
                    ctx.app_dir,
                    ["-t".into(), IMAGE_TAG.into()],
                );
                apply_proxy(&mut cmd, ctx);
                cmd
            }),
        };
        // A wipe that failed left a half-wiped store on the cache drive, and a process the
        // sweep couldn't kill may still be writing to it: keep none of it.
        ctx.cache_forfeited |= store.forfeited || supervise::left_survivors();
        built
    }

    fn compile(&self, ctx: &mut BuildContext) -> Result<BuildOutput> {
        // Offline: flatten + read config from the image built during fetch (or, two-phase,
        // built now on top of the fetch stage).
        let buildah = storage::open_for_compile(ctx)?;
        if let Some(stage) = ctx.fetch_stage.as_deref() {
            two_phase::offline(&buildah, ctx, stage, &dockerfile_path(ctx)?)?;
        }

        // Working container from the built image, then mount its merged rootfs.
        // `buildah mount` applies every layer's whiteouts/opaque-dirs for us, so
        // we ingest one already-merged tree — no hand-rolled OCI layer assembly.
        buildah.run("buildah from", ["from", "--name", WORK_CTR, IMAGE_TAG])?;
        let mountpoint = buildah.capture("buildah mount", ["mount", WORK_CTR])?;
        let mountpoint = PathBuf::from(mountpoint.trim());
        if !mountpoint.is_dir() {
            anyhow::bail!(
                "buildah mount returned a non-directory: {}",
                mountpoint.display()
            );
        }

        // OCI image config → launch command/env/working_dir.
        let config_json = buildah.capture(
            "buildah inspect",
            [
                "inspect",
                "--type",
                "image",
                "--format",
                "{{json .OCIv1.Config}}",
                IMAGE_TAG,
            ],
        )?;
        let launch = oci_config_to_launch(&config_json)
            .context("translating OCI image config into a launch spec")?;

        // The single self-contained App layer is the whole merged rootfs (its own
        // libc, /bin/sh, entrypoint) — NOT rooted under /app like the bun layer.
        let app_layer = Layer {
            name: "app".to_string(),
            path: mountpoint,
            types: LayerTypes {
                build: false,
                launch: true,
                cache: false,
            },
            role: LayerRole::App,
        };

        Ok(BuildOutput {
            layers: vec![app_layer],
            processes: vec![Process {
                r#type: "web".to_string(),
                command: launch.argv,
                default: true,
            }],
            env: launch.env,
            working_dir: Some(launch.working_dir),
        })
    }
}

/// A launch spec distilled from an OCI image config.
#[derive(Debug, PartialEq, Eq)]
pub struct Launch {
    /// Effective argv: `Entrypoint` ++ `Cmd` (OCI semantics).
    pub argv: Vec<String>,
    /// Launch env from the image's `Env` (`KEY=VALUE` pairs).
    pub env: BTreeMap<String, String>,
    /// `WorkingDir`, defaulting to `/`.
    pub working_dir: String,
}

/// The OCI image config subset we honour (`buildah inspect .OCIv1.Config`). All
/// fields are optional and may be JSON `null` — hence `Option`.
#[derive(Debug, Default, Deserialize)]
struct OciConfig {
    #[serde(default, rename = "Entrypoint")]
    entrypoint: Option<Vec<String>>,
    #[serde(default, rename = "Cmd")]
    cmd: Option<Vec<String>>,
    #[serde(default, rename = "Env")]
    env: Option<Vec<String>>,
    #[serde(default, rename = "WorkingDir")]
    working_dir: Option<String>,
}

/// Translate an OCI image-config JSON string into a [`Launch`]. Pure (no I/O) so
/// it is unit-tested without buildah.
///
/// OCI semantics: the effective command is `Entrypoint` followed by `Cmd`.
/// Dockerfile shell-form (`CMD foo bar`) is normalised by buildah to exec-form
/// (`["/bin/sh","-c","foo bar"]`) in the stored config, so reading the arrays is
/// faithful. An empty result is an error — the host would otherwise substitute
/// `/bin/sh`, which is never what a deployed server wants.
pub fn oci_config_to_launch(config_json: &str) -> Result<Launch> {
    let cfg: OciConfig = serde_json::from_str(config_json)
        .with_context(|| format!("parsing OCI image config: {config_json}"))?;

    let mut argv = cfg.entrypoint.unwrap_or_default();
    argv.extend(cfg.cmd.unwrap_or_default());
    if argv.is_empty() {
        anyhow::bail!(
            "image declares no ENTRYPOINT or CMD — add one to the Dockerfile, or set `command = [...]` in jkbase.toml"
        );
    }

    let mut env = BTreeMap::new();
    for kv in cfg.env.unwrap_or_default() {
        if let Some((k, v)) = kv.split_once('=') {
            env.insert(k.to_string(), v.to_string());
        }
    }

    let working_dir = match cfg.working_dir {
        Some(d) if !d.is_empty() => d,
        _ => "/".to_string(),
    };

    Ok(Launch {
        argv,
        env,
        working_dir,
    })
}

/// The Dockerfile's path under the app dir; `Err` if it isn't there.
fn dockerfile_path(ctx: &BuildContext) -> Result<PathBuf> {
    let dockerfile = ctx.dockerfile.as_deref().unwrap_or("Dockerfile");
    let path = ctx.app_dir.join(dockerfile);
    if !path.exists() {
        anyhow::bail!(
            "Dockerfile not found at {} (set `dockerfile = \"<path>\"` in jkbase.toml)",
            path.display()
        );
    }
    Ok(path)
}

/// `buildah build` of `dockerfile` in `context`, with `flags` (`--target`, `-t`, …). Every
/// build of a target uses these same base arguments, so a step cached by one invocation is a
/// cache hit for the next (the two-phase reuse guard depends on it).
fn build_command(
    buildah: &Buildah,
    dockerfile: &Path,
    context: &Path,
    flags: impl IntoIterator<Item = OsString>,
) -> Command {
    let mut cmd = buildah.cmd();
    cmd.arg("build")
        // Cache every step as an image, so the next build of this target reuses the
        // unchanged prefix (buildah's default for `build` is no step cache).
        .arg("--layers")
        // chroot isolation: no nested pid/user-ns gymnastics for RUN steps in
        // the constrained guest; we are already root inside the sealed VM.
        .arg("--isolation")
        .arg("chroot")
        // host networking: RUN steps share the VM's net namespace and reach the
        // egress proxy via HTTP_PROXY — no netavark/CNI bridge (which needs the
        // read-only /run/lock + a netavark binary we don't ship).
        .arg("--network")
        .arg("host")
        .args(flags)
        .arg("-f")
        .arg(dockerfile)
        .arg(context);
    cmd
}

/// Apply the egress-proxy env so `FROM`/`RUN` reach the network through the proxy
/// (fetch phase only). `BUILDAH_*`/standard proxy vars are honoured by buildah and
/// inherited by `RUN` steps under chroot isolation.
fn apply_proxy(cmd: &mut Command, ctx: &BuildContext) {
    if let Some(proxy) = &ctx.proxy {
        cmd.env("HTTP_PROXY", proxy)
            .env("HTTPS_PROXY", proxy)
            .env("http_proxy", proxy)
            .env("https_proxy", proxy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entrypoint_and_cmd_concatenate() {
        let cfg = r#"{"Entrypoint":["docker-entrypoint.sh"],"Cmd":["node","server.js"]}"#;
        let l = oci_config_to_launch(cfg).unwrap();
        assert_eq!(l.argv, vec!["docker-entrypoint.sh", "node", "server.js"]);
        assert_eq!(l.working_dir, "/");
    }

    #[test]
    fn cmd_only_and_env_and_workdir() {
        let cfg = r#"{"Cmd":["/app/server"],"Env":["PATH=/usr/bin:/bin","PORT=3000"],"WorkingDir":"/app"}"#;
        let l = oci_config_to_launch(cfg).unwrap();
        assert_eq!(l.argv, vec!["/app/server"]);
        assert_eq!(l.env.get("PATH").map(String::as_str), Some("/usr/bin:/bin"));
        assert_eq!(l.env.get("PORT").map(String::as_str), Some("3000"));
        assert_eq!(l.working_dir, "/app");
    }

    #[test]
    fn shell_form_cmd_is_already_normalised_by_buildah() {
        // Dockerfile `CMD npm start` → buildah stores exec-form with /bin/sh -c.
        let cfg = r#"{"Cmd":["/bin/sh","-c","npm start"]}"#;
        let l = oci_config_to_launch(cfg).unwrap();
        assert_eq!(l.argv, vec!["/bin/sh", "-c", "npm start"]);
    }

    #[test]
    fn null_fields_default_cleanly() {
        // buildah emits explicit nulls for unset fields.
        let cfg = r#"{"Entrypoint":null,"Cmd":["/server"],"Env":null,"WorkingDir":null}"#;
        let l = oci_config_to_launch(cfg).unwrap();
        assert_eq!(l.argv, vec!["/server"]);
        assert!(l.env.is_empty());
        assert_eq!(l.working_dir, "/");
    }

    #[test]
    fn empty_entrypoint_and_cmd_is_an_error() {
        let cfg = r#"{"Env":["FOO=bar"]}"#;
        assert!(oci_config_to_launch(cfg).is_err());
        // Empty arrays too.
        assert!(oci_config_to_launch(r#"{"Entrypoint":[],"Cmd":[]}"#).is_err());
    }

    #[test]
    fn env_without_equals_is_skipped() {
        let cfg = r#"{"Cmd":["/s"],"Env":["GOOD=1","MALFORMED","ALSO=2"]}"#;
        let l = oci_config_to_launch(cfg).unwrap();
        assert_eq!(l.env.len(), 2);
        assert_eq!(l.env.get("GOOD").map(String::as_str), Some("1"));
        assert_eq!(l.env.get("ALSO").map(String::as_str), Some("2"));
    }
}
