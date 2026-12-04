//! `[servers.*]` targets: build source/context resolution, the build strategy
//! ([`Builder`]: buildpack auto-detection or a server-side Dockerfile build), validation,
//! and the host-side translate into the on-disk `ServerManifest`.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

use super::parse_duration_secs;

/// Normalise a build-context path: strip a leading `./`, drop a trailing `/`, and
/// treat the empty string as the project root `"."`. Pure string hygiene — traversal
/// safety (`..`/absolute) is enforced by `validate_manifest`.
fn norm_ctx(p: &str) -> &str {
    let p = p.trim_start_matches("./").trim_end_matches('/');
    if p.is_empty() { "." } else { p }
}

/// Express `source` RELATIVE TO `context` (both project-root-relative). Returns `"."`
/// when they denote the same directory (the common case: `context` unset → equals
/// `source`). When `source` is `<context>/<rest>` the result is `<rest>`. When
/// `source` is NOT under `context` (a misconfig that `validate_manifest` rejects),
/// the un-stripped `source` is returned so callers still produce a deterministic,
/// traversal-free token (the in-VM build then fails with a clear "dir not found").
pub fn rel_within(context: &str, source: &str) -> String {
    let ctx = norm_ctx(context);
    let src = norm_ctx(source);
    if ctx == "." {
        return src.to_string();
    }
    if ctx == src {
        return ".".to_string();
    }
    match src.strip_prefix(ctx).and_then(|r| r.strip_prefix('/')) {
        Some(rest) if !rest.is_empty() => rest.to_string(),
        _ => src.to_string(),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Source directory the platform builds (zero-config buildpacks). The
    /// default path; preferred over `dockerfile`.
    #[serde(default)]
    pub source: Option<String>,
    /// Build CONTEXT directory (relative to the project root) mounted as the build
    /// root, Docker-context style. Defaults to `source` when omitted, so unset
    /// behaviour is byte-identical to before this field existed. Set it WIDER than
    /// `source` (e.g. the workspace root) so a `source` crate that path-depends on an
    /// in-repo sibling (`plotweb-common = { path = "../crates/plotweb-common" }`)
    /// builds: the sibling is now inside the mounted context. `source` must be inside
    /// `context` (validated at deploy). See `docs/monorepo-build-context.md`.
    #[serde(default)]
    pub context: Option<String>,
    /// Build strategy: `auto` (buildpack detect, default) or `dockerfile` (the
    /// gated escape hatch). Auto-detected when omitted.
    #[serde(default)]
    pub builder: Option<String>,
    /// Source language hint for buildpack selection; auto-detected when omitted.
    #[serde(default)]
    pub language: Option<String>,
    /// Optional Dockerfile path (the BYO escape hatch). No longer required now
    /// that buildpacks are the default; kept for the `builder = "dockerfile"`
    /// path and for backward-compatible parsing of older manifests.
    #[serde(default)]
    pub dockerfile: Option<String>,
    /// Two-phase Dockerfile mode (`builder = "dockerfile"` only): the `FROM … AS <name>`
    /// stage built ONLINE, inside the network window; the host then seals and the rest of
    /// the Dockerfile builds OFFLINE, for as long as the project's build timeout allows.
    /// Absent → single-phase (the whole build inside the window). The host checks only the
    /// grammar ([`jkbuild_types::dockerfile::is_valid_stage_name`]); the build VM checks the
    /// stage exists. See `docs/dockerfile-long-builds-design.md` §4.
    #[serde(default)]
    pub fetch_stage: Option<String>,
    pub port: u16,
    pub health_check: Option<HealthCheckConfig>,
    #[serde(default)]
    pub volumes: Vec<VolumeConfig>,
    /// Explicit launch command override (argv). When set, it REPLACES the
    /// buildpack-derived start command — for monorepos (whose start may live in a
    /// workspace) or any app whose start isn't auto-derivable without a root `start`
    /// script. `cmd[0]` must be absolute (e.g. `/opt/bun/bin/bun`); the runtime
    /// clears the environment, so it can't rely on `PATH`.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Paths to leave OUT of this target's build input, as globs relative to the build
    /// context (Docker-context style: anchored at the context root, `*` stays within one
    /// path segment, `**` crosses them — `docs`, `*.pimble`, `**/fixtures`). A match
    /// removes the entry (a directory with its whole subtree) from BOTH the mounted build
    /// source and the target's build key, so a change there never forces a rebuild and a
    /// build can never depend on it. Added to the automatic exclusions (other sites'
    /// committed `public` dirs and `jkbase.toml`).
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// Resolved build strategy for a `[servers.*]` target. `Auto` runs zero-config
/// buildpack detection; `Dockerfile` is the gated escape hatch — the platform
/// builds a user-supplied Dockerfile *server-side* (in the build VM) and runs the
/// resulting image as a single self-contained runtime layer (`image/self`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builder {
    Auto,
    Dockerfile,
}

impl ServerConfig {
    /// The build source subdir: explicit `source`, else the Dockerfile's parent
    /// directory (legacy manifests), else the project root (`.`).
    pub fn source_dir(&self) -> &str {
        if let Some(s) = self.source.as_deref() {
            return s;
        }
        if let Some(df) = self.dockerfile.as_deref() {
            return Path::new(df)
                .parent()
                .and_then(|p| p.to_str())
                .unwrap_or(".");
        }
        "."
    }

    /// The build CONTEXT subdir mounted as the build root. Explicit `context`,
    /// else the `source_dir()` (so unset → identical to mounting just the source).
    pub fn context_dir(&self) -> &str {
        match self.context.as_deref() {
            Some(c) => c,
            None => self.source_dir(),
        }
    }

    /// The source path interpreted RELATIVE TO [`Self::context_dir`] — i.e. where,
    /// inside the mounted context, this target's build root lives. `"."` when
    /// `context` is unset (or equals `source`), preserving today's behaviour.
    pub fn build_subdir(&self) -> String {
        rel_within(self.context_dir(), self.source_dir())
    }

    /// Resolve the `builder` field to a [`Builder`]. Defaults to `Auto` when
    /// omitted; errors on an unrecognised value (previously this was silently
    /// ignored — a footgun where `builder = "dockerfile"` got a buildpack build).
    pub fn builder(&self) -> Result<Builder> {
        match self.builder.as_deref().map(str::trim) {
            None | Some("") | Some("auto") => Ok(Builder::Auto),
            Some("dockerfile") => Ok(Builder::Dockerfile),
            Some(other) => {
                anyhow::bail!("unknown builder {other:?} (expected \"auto\" or \"dockerfile\")")
            }
        }
    }

    /// The Dockerfile path (relative to the source tree root) for
    /// `builder = "dockerfile"`: the explicit `dockerfile` field, else
    /// `<source_dir>/Dockerfile`.
    pub fn dockerfile_path(&self) -> String {
        if let Some(df) = self.dockerfile.as_deref() {
            return df.to_string();
        }
        match self.source_dir() {
            "." => "Dockerfile".to_string(),
            dir => format!("{}/Dockerfile", dir.trim_end_matches('/')),
        }
    }

    /// Validate the build-strategy fields for this server. Run at deploy
    /// preflight. File existence (the Dockerfile actually being present) is
    /// checked where the source tree is available — the CLI and the build VM.
    pub fn validate(&self, server_name: &str) -> Result<()> {
        let builder = self.builder()?;
        if builder == Builder::Dockerfile && self.language.is_some() {
            // A Dockerfile carries its own runtime; a language hint would key a
            // platform runtime layer that the single self-contained image must
            // not stack. Mutually exclusive — almost certainly a misconfig.
            anyhow::bail!(
                "[servers.{server_name}]: `language` is not valid with `builder = \"dockerfile\"` (the image carries its own runtime)"
            );
        }
        if let Some(stage) = self.fetch_stage.as_deref() {
            if builder != Builder::Dockerfile {
                anyhow::bail!(
                    "[servers.{server_name}]: `fetch_stage` is only valid with `builder = \"dockerfile\"` (it names the Dockerfile stage built online)"
                );
            }
            if !jkbuild_types::dockerfile::is_valid_stage_name(stage) {
                anyhow::bail!(
                    "[servers.{server_name}]: fetch_stage {stage:?} is not a Dockerfile stage name: use 1 to {} characters, a lower-case letter first, then lower-case letters, digits, `_`, `.` or `-` (the stage's `FROM … AS <name>`)",
                    jkbuild_types::dockerfile::MAX_STAGE_NAME_LEN
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HealthCheckConfig {
    pub path: Option<String>,
    pub interval: Option<String>,
    pub timeout: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VolumeConfig {
    pub name: String,
    pub mount: String,
}

impl ServerConfig {
    /// Assemble the on-disk `ServerManifest` JSON for this server: build-derived
    /// `cmd`/`env`/`working_dir` overlaid with the manifest-authoritative
    /// `port`/`health_check`/`volumes` from jkbase.toml. This is the §5a
    /// OCI-config → ServerManifest translate, performed host-side after the build.
    pub fn manifest_value(
        &self,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        working_dir: &str,
    ) -> serde_json::Value {
        let volumes: Vec<serde_json::Value> = self
            .volumes
            .iter()
            .map(|v| serde_json::json!({ "name": v.name, "mount": v.mount }))
            .collect();
        serde_json::json!({
            "port": self.port,
            "cmd": if cmd.is_empty() { vec!["/bin/sh".to_string()] } else { cmd },
            "env": env,
            "working_dir": working_dir,
            "health_check": self.health_check.as_ref().map(|h| serde_json::json!({
                "path": h.path.as_deref().unwrap_or("/"),
                "interval_secs": parse_duration_secs(h.interval.as_deref().unwrap_or("10s")),
                "timeout_secs": parse_duration_secs(h.timeout.as_deref().unwrap_or("5s")),
            })),
            "volumes": volumes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProjectConfig, SiteConfig};

    #[test]
    fn server_command_override_parses_and_defaults_none() {
        let cfg: ProjectConfig = toml::from_str(
            r#"
            [project]
            name = "demo"
            [servers.web]
            source = "."
            language = "bun"
            port = 3000
            command = ["/opt/bun/bin/bun", "run", "--filter", "web", "start"]
            [servers.api]
            source = "./api"
            language = "bun"
            port = 4000
        "#,
        )
        .unwrap();
        assert_eq!(
            cfg.servers["web"].command.as_deref(),
            Some(
                &[
                    "/opt/bun/bin/bun".to_string(),
                    "run".into(),
                    "--filter".into(),
                    "web".into(),
                    "start".into()
                ][..]
            )
        );
        assert!(
            cfg.servers["api"].command.is_none(),
            "command defaults to None"
        );
    }

    #[test]
    fn rel_within_expresses_source_relative_to_context() {
        // Context unset/equal-to-source semantics collapse to ".".
        assert_eq!(rel_within(".", "."), ".");
        assert_eq!(rel_within("web", "web"), ".");
        assert_eq!(rel_within("./web/", "web"), ".");
        // A wider context yields the source's path within it.
        assert_eq!(rel_within(".", "web"), "web");
        assert_eq!(rel_within(".", "./crates/api"), "crates/api");
        assert_eq!(rel_within("apps", "apps/web"), "web");
        // Source NOT under context → returned unchanged (validate_manifest rejects it;
        // the token stays deterministic and traversal-free regardless).
        assert_eq!(rel_within("apps", "services/api"), "services/api");
    }

    #[test]
    fn context_unset_is_identical_to_mounting_source() {
        // Regression guard for the #1 review concern: when `context` is omitted, the
        // context subdir IS the source and the build subdir is "." — byte-identical to
        // the pre-`context` build path (mount the source, build at its root).
        let server: ServerConfig = toml::from_str("source = \"./web\"\nport = 3000\n").unwrap();
        assert_eq!(server.context_dir(), "./web");
        assert_eq!(server.build_subdir(), ".");

        let site: SiteConfig = toml::from_str("source = \"./web\"\nbuild = \"trunk\"\n").unwrap();
        assert_eq!(site.context_dir(), "./web");
        assert_eq!(site.build_subdir(), ".");
    }

    #[test]
    fn context_set_widens_root_and_keeps_source_as_build_subdir() {
        // `context = "."`, `source = "web"`: mount the repo root, build in web/.
        let server: ServerConfig =
            toml::from_str("source = \"web\"\ncontext = \".\"\nport = 3000\n").unwrap();
        assert_eq!(server.context_dir(), ".");
        assert_eq!(server.build_subdir(), "web");

        let site: SiteConfig =
            toml::from_str("source = \"web\"\ncontext = \".\"\nbuild = \"trunk\"\n").unwrap();
        assert_eq!(site.context_dir(), ".");
        assert_eq!(site.build_subdir(), "web");
    }

    #[test]
    fn server_manifest_translate_overlays_toml() {
        let cfg: ProjectConfig = toml::from_str(
            r#"
            [project]
            name = "demo"
            [servers.web]
            source = "./server"
            port = 8000
            [servers.web.health_check]
            path = "/healthz"
            interval = "2m"
            timeout = "5s"
            [[servers.web.volumes]]
            name = "data"
            mount = "/data"
            "#,
        )
        .unwrap();
        let web = &cfg.servers["web"];
        assert_eq!(web.source_dir(), "./server");

        let mut env = HashMap::new();
        env.insert("FOO".to_string(), "bar".to_string());
        let m = web.manifest_value(vec!["./app".to_string()], env, "/srv");
        assert_eq!(m["port"], 8000); // jkbase.toml authoritative
        assert_eq!(m["cmd"][0], "./app"); // build-derived
        assert_eq!(m["working_dir"], "/srv");
        assert_eq!(m["env"]["FOO"], "bar");
        assert_eq!(m["health_check"]["path"], "/healthz");
        assert_eq!(m["health_check"]["interval_secs"], 120); // 2m
        assert_eq!(m["health_check"]["timeout_secs"], 5);
        assert_eq!(m["volumes"][0]["mount"], "/data");

        // Legacy dockerfile manifests still parse and resolve a source dir.
        let legacy: ProjectConfig =
            toml::from_str("[servers.api]\ndockerfile = \"./api/Dockerfile\"\nport = 3000\n")
                .unwrap();
        assert_eq!(legacy.servers["api"].source_dir(), "./api");
    }

    #[test]
    fn builder_resolves_and_validates() {
        // Default (omitted) and explicit "auto" both resolve to Auto.
        let cfg: ProjectConfig =
            toml::from_str("[servers.web]\nsource = \"./web\"\nport = 8000\n").unwrap();
        let web = &cfg.servers["web"];
        assert_eq!(web.builder().unwrap(), Builder::Auto);
        web.validate("web").unwrap();

        // Explicit dockerfile builder.
        let cfg: ProjectConfig = toml::from_str(
            "[servers.api]\nbuilder = \"dockerfile\"\ndockerfile = \"./api/Dockerfile\"\nport = 3000\n",
        )
        .unwrap();
        let api = &cfg.servers["api"];
        assert_eq!(api.builder().unwrap(), Builder::Dockerfile);
        assert_eq!(api.dockerfile_path(), "./api/Dockerfile");
        api.validate("api").unwrap();

        // Dockerfile path defaults to <source_dir>/Dockerfile when unspecified.
        let cfg: ProjectConfig = toml::from_str(
            "[servers.api]\nbuilder = \"dockerfile\"\nsource = \"./svc\"\nport = 3000\n",
        )
        .unwrap();
        assert_eq!(cfg.servers["api"].dockerfile_path(), "./svc/Dockerfile");
        let cfg: ProjectConfig =
            toml::from_str("[servers.api]\nbuilder = \"dockerfile\"\nport = 3000\n").unwrap();
        assert_eq!(cfg.servers["api"].dockerfile_path(), "Dockerfile");

        // Unknown builder is rejected (no longer silently ignored).
        let cfg: ProjectConfig =
            toml::from_str("[servers.api]\nbuilder = \"podman\"\nport = 3000\n").unwrap();
        assert!(cfg.servers["api"].builder().is_err());

        // builder = "dockerfile" + language hint is mutually exclusive.
        let cfg: ProjectConfig = toml::from_str(
            "[servers.api]\nbuilder = \"dockerfile\"\nlanguage = \"node\"\nport = 3000\n",
        )
        .unwrap();
        assert!(cfg.servers["api"].validate("api").is_err());
    }

    fn server(toml: &str) -> ServerConfig {
        let mut cfg: ProjectConfig = toml::from_str(toml).unwrap();
        cfg.servers.remove("api").unwrap()
    }

    #[test]
    fn fetch_stage_needs_the_dockerfile_builder_and_a_stage_name() {
        let df = "[servers.api]\nbuilder = \"dockerfile\"\nport = 3000\n";
        assert_eq!(server(df).fetch_stage, None, "absent: single-phase");

        let api = server(&format!("{df}fetch_stage = \"deps\"\n"));
        assert_eq!(api.fetch_stage.as_deref(), Some("deps"));
        api.validate("api").unwrap();
        server(&format!("{df}fetch_stage = \"fetch.v2-x_1\"\n"))
            .validate("api")
            .unwrap();

        // Only a Dockerfile build has stages.
        for other in ["", "builder = \"auto\"\n"] {
            let api = server(&format!(
                "[servers.api]\n{other}fetch_stage = \"deps\"\nport = 3000\n"
            ));
            let err = api.validate("api").unwrap_err().to_string();
            assert!(
                err.contains("only valid with `builder = \"dockerfile\"`"),
                "{err}"
            );
        }

        // The grammar: what a stage name can be, and a single safe cmdline token.
        for bad in [
            "",
            "Deps",
            "1deps",
            "-x",
            "deps stage",
            "deps;reboot",
            "a/b",
            "x=y",
        ] {
            let api = server(&format!("{df}fetch_stage = {bad:?}\n"));
            let err = api.validate("api").unwrap_err().to_string();
            assert!(
                err.contains("is not a Dockerfile stage name"),
                "{bad:?}: {err}"
            );
        }
        let long = "a".repeat(65);
        assert!(
            server(&format!("{df}fetch_stage = \"{long}\"\n"))
                .validate("api")
                .is_err()
        );
    }
}
