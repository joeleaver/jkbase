//! The per-target build work a manifest fans out to, and how targets are named on disk.

use super::dockerfile::dockerfile_relpath;
use jkbase_common::config::{Builder, ProjectConfig};
use jkbase_control::store::TargetKind;

/// One unit of build work fanned out to its own build VM.
#[derive(Clone)]
pub(super) struct TargetSpec {
    pub(super) name: String,
    pub(super) kind: TargetKind,
    /// Build CONTEXT subdir, relative to the unpacked source root. This is the dir
    /// turned into the RO source image and mounted at `/src` in the build VM. It
    /// defaults to the target's `source` (see [`TargetSpec::build_subdir`]), so the
    /// no-`context` path is identical to today's "mount just the source subdir".
    /// When set wider than the source (e.g. a workspace root), an in-repo sibling
    /// path-dep is inside the mount and resolves.
    pub(super) context_subdir: String,
    /// The target's `source` path interpreted RELATIVE TO `context_subdir` — i.e.
    /// WHERE, inside the mounted context, the build actually runs (detect + the
    /// buildpack `app_dir`). `"."` when `context` is unset (build at the context
    /// root), preserving today's behaviour.
    pub(super) build_subdir: String,
    pub(super) language: Option<String>,
    /// Build strategy (`auto` buildpack detect, or the `dockerfile` escape hatch).
    pub(super) builder: Builder,
    /// Dockerfile path relative to `build_subdir` (i.e. relative to the buildpack's
    /// app_dir, `<context>/<build_subdir>` in the VM), for `builder = "dockerfile"`.
    /// `None` otherwise.
    pub(super) dockerfile: Option<String>,
    /// Two-phase mode's online stage (`fetch_stage`), for `builder = "dockerfile"` only (the
    /// config refuses it otherwise). `None` → single-phase.
    pub(super) fetch_stage: Option<String>,
    /// The target's `exclude` globs (relative to the context): what its build input leaves out.
    pub(super) exclude: Vec<String>,
}

impl TargetSpec {
    /// The target's source dir relative to the PROJECT root (context + build subdir), which is
    /// what `exclusion_hints` compares site dirs against.
    pub(super) fn build_subdir_in_project(&self) -> String {
        match (self.context_subdir.trim_end_matches('/'), self.build_subdir.as_str()) {
            (_, ".") => self.context_subdir.clone(),
            (".", sub) | ("", sub) => sub.to_string(),
            (ctx, sub) => format!("{ctx}/{sub}"),
        }
    }
}

pub(super) fn enumerate_targets(config: &ProjectConfig) -> Vec<TargetSpec> {
    let mut specs: Vec<TargetSpec> = Vec::new();
    for (name, f) in &config.functions {
        specs.push(TargetSpec {
            name: name.clone(),
            kind: TargetKind::Function,
            // Functions have no `context` knob (they take the wasm path); the context is
            // the source and the build runs at its root — identical to before.
            context_subdir: f.source.clone(),
            build_subdir: ".".to_string(),
            language: f.language.clone(),
            builder: Builder::Auto, // functions take the wasm path, never a Dockerfile
            dockerfile: None,
            fetch_stage: None,
            exclude: f.exclude.clone(),
        });
    }
    for (name, s) in &config.servers {
        // `builder` was validated at intake (see run_inner); default to Auto on the
        // (already-rejected) error path rather than panicking here.
        let builder = s.builder().unwrap_or(Builder::Auto);
        let dockerfile = (builder == Builder::Dockerfile)
            .then(|| dockerfile_relpath(&s.dockerfile_path(), s.source_dir()));
        specs.push(TargetSpec {
            name: name.clone(),
            kind: TargetKind::Server,
            // Context defaults to `source` → build_subdir "." (today's behaviour). When
            // `context` is set wider, mount it and build in the source subdir within it.
            context_subdir: s.context_dir().to_string(),
            build_subdir: s.build_subdir(),
            language: s.language.clone(),
            builder,
            dockerfile,
            fetch_stage: (builder == Builder::Dockerfile)
                .then(|| s.fetch_stage.clone())
                .flatten(),
            exclude: s.exclude.clone(),
        });
    }
    // Built sites ([sites.<name>] with `build = "..."`): one static build target each,
    // building from `source` and producing a static tree the host serves as that site.
    // The build strategy (trunk) selects the in-VM buildpack via the language hint.
    for (name, site) in &config.sites {
        // `build` was validated at intake; ignore an (already-rejected) bad value here.
        let Ok(Some(strategy)) = site.build_strategy() else {
            continue;
        };
        let language = match strategy {
            jkbase_common::config::SiteBuild::Trunk => Some("trunk".to_string()),
        };
        specs.push(TargetSpec {
            name: name.clone(),
            kind: TargetKind::Static,
            // Context defaults to `source` → build_subdir "." (today's behaviour). A
            // wider `context` lets a trunk frontend resolve in-repo sibling path-deps.
            context_subdir: site.context_dir().to_string(),
            build_subdir: site.build_subdir(),
            language,
            builder: Builder::Auto, // built sites take the buildpack path, never a Dockerfile
            dockerfile: None,
            fetch_stage: None,
            exclude: site.exclude.clone(),
        });
    }
    // Deterministic order regardless of HashMap iteration.
    specs.sort_by(|a, b| (kind_name(a.kind), &a.name).cmp(&(kind_name(b.kind), &b.name)));
    specs
}

/// The jkbase.toml table a target's settings live under, for advice the tenant can paste.
pub(super) fn config_section(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::Function => "functions",
        TargetKind::Server => "servers",
        TargetKind::Static => "sites",
    }
}

pub(super) fn kind_name(kind: TargetKind) -> &'static str {
    match kind {
        TargetKind::Function => "function",
        TargetKind::Server => "server",
        TargetKind::Static => "static",
    }
}

/// The per-target namespace for this build's scratch files and its build-cache entries.
/// `sanitize` maps `_` and `-` alike, so two legal target names (`api_v1`, `api-v1`) would
/// otherwise share a tag — and with a concurrent fan-out, each other's input/output files.
/// A short digest of the real name makes it injective.
pub(super) fn target_tag(spec: &TargetSpec) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(spec.name.as_bytes());
    let short: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}", kind_name(spec.kind), sanitize(&spec.name), short)
}

/// The host-wide id of the VM that builds `spec`: `b<build>-<f|s|t>-<32 hex>`.
///
/// P0: it names the jail (drives, API socket), the cgroup leaf and the host I/O group, which
/// every project's builds share a namespace for. A build number counts PER PROJECT and a target
/// name is the tenant's, so neither tells two tenants' builds apart: the digest covers the
/// project (unique on the host), the build and the target's exact name, each length-prefixed, so
/// no choice of names moves a boundary between them and nothing is lost to sanitizing or
/// truncation. The rest is for the operator. At most 56 characters of the jailer's 64.
pub(super) fn build_vm_id(project_id: &str, build_id: u64, spec: &TargetSpec) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let build = build_id.to_string();
    for field in [project_id, &build, kind_name(spec.kind), &spec.name] {
        h.update((field.len() as u64).to_le_bytes());
        h.update(field.as_bytes());
    }
    let digest: String = h.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let kind = match spec.kind {
        TargetKind::Function => 'f',
        TargetKind::Server => 's',
        TargetKind::Static => 't',
    };
    format!("b{build_id}-{kind}-{digest}")
}

/// Sanitize a name into `[a-z0-9-]` for use in file tags. Not injective: anything named by it
/// needs a digest of the real name too ([`target_tag`]).
pub(super) fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}
