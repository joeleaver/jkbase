//! Static hosting: the legacy single-site `[hosting]` block, `[sites.*]` targets (committed
//! or built server-side), and the [`ResolvedSite`] routing shape both resolve to.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{EgressPolicy, HeadersConfig, rel_within};

#[derive(Debug, Serialize, Deserialize)]
pub struct HostingConfig {
    /// The folder served at `/`. Omitted, the project folder is, if the project declares nothing
    /// else that runs or serves; with anything else, no files are.
    pub public: Option<String>,
    pub spa: Option<bool>,
    /// Project-default PUBLIC-egress policy for every function that omits its own
    /// `egress`. A CEILING, not merely a default: a function may narrow it but never
    /// widen past it (see [`resolve_egress`](super::resolve_egress)).
    #[serde(default)]
    pub function_egress: Option<EgressPolicy>,
    /// `[hosting.headers]`: as [`SiteConfig::headers`], for the default site.
    #[serde(default, skip_serializing_if = "HeadersConfig::is_empty")]
    pub headers: HeadersConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteConfig {
    /// The static directory served for this site. For a COMMITTED site (no `build`)
    /// this is REQUIRED — the pre-built content (the historical behaviour). `None`
    /// (omitted) is only legal for a BUILT site (`build` set), where it is ignored:
    /// the platform builds the content from `source` and serves the produced tree.
    /// Left `Option` (not defaulted to ".") on purpose: a blanket "." default would
    /// silently serve the entire source tree for a committed site that forgot
    /// `public` — `validate_manifest` rejects that instead.
    #[serde(default)]
    pub public: Option<String>,
    pub spa: Option<bool>,
    pub prefix: Option<String>,
    /// Optional hostname binding: a bare label (`docs` → `docs.jkbase.app`) or a
    /// full custom domain (`docs.example.com`). When set, this site is served on
    /// that host rather than (only) by path prefix.
    pub domain: Option<String>,
    /// Source directory the platform BUILDS this site from when `build` is set
    /// (e.g. a Rust/WASM frontend crate). Relative to the project root. Required
    /// when `build` is set; ignored otherwise.
    #[serde(default)]
    pub source: Option<String>,
    /// Build CONTEXT directory mounted as the build root for a BUILT site (Docker-context
    /// style). Defaults to `source` when omitted, so unset behaviour is byte-identical.
    /// Set it wider than `source` (e.g. the workspace root) so a `trunk` frontend crate
    /// that path-depends on an in-repo sibling builds. `source` must be inside `context`
    /// (validated at deploy). Ignored for a committed site (no `build`). See
    /// `docs/monorepo-build-context.md`.
    #[serde(default)]
    pub context: Option<String>,
    /// Build strategy for this site: `"trunk"` to build a Rust/WASM frontend with
    /// the trunk buildpack server-side and serve the produced static tree. Absent
    /// (the default) → a committed static site served from `public`, unchanged.
    #[serde(default)]
    pub build: Option<String>,
    /// Paths to leave OUT of this site's build input (built sites only; ignored for a committed site), as globs relative to the build
    /// context (Docker-context style: anchored at the context root, `*` stays within one
    /// path segment, `**` crosses them — `docs`, `*.pimble`, `**/fixtures`). A match
    /// removes the entry (a directory with its whole subtree) from BOTH the mounted build
    /// source and the target's build key, so a change there never forces a rebuild and a
    /// build can never depend on it. Added to the automatic exclusions (other sites'
    /// committed `public` dirs and `jkbase.toml`).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// `[sites.<name>.headers]`: response headers for this site's files, and per path within
    /// it. Checked by `jkbase_routing::headers`, at deploy and again where they are served.
    #[serde(default, skip_serializing_if = "HeadersConfig::is_empty")]
    pub headers: HeadersConfig,
}

/// Resolved build strategy for a `[sites.*]` target. `None` (committed content) is
/// the default; `Trunk` builds a Rust/WASM frontend server-side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteBuild {
    /// A Rust/WASM frontend built with the `trunk` buildpack.
    Trunk,
}

impl SiteConfig {
    /// Resolve the `build` field. `None` → a committed static site (no build).
    /// Errors on an unrecognised value so a typo doesn't silently ship un-built
    /// source as static content.
    pub fn build_strategy(&self) -> Result<Option<SiteBuild>> {
        match self.build.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some("trunk") => Ok(Some(SiteBuild::Trunk)),
            Some(other) => anyhow::bail!("unknown site build {other:?} (expected \"trunk\")"),
        }
    }

    /// The source directory the platform builds this site from (built sites only).
    /// Defaults to the project root when `build` is set but `source` is omitted.
    pub fn build_source(&self) -> &str {
        self.source.as_deref().unwrap_or(".")
    }

    /// The build CONTEXT subdir mounted as the build root. Explicit `context`, else
    /// the `build_source()` (so unset → identical to mounting just the source).
    pub fn context_dir(&self) -> &str {
        self.context
            .as_deref()
            .unwrap_or_else(|| self.build_source())
    }

    /// The source path relative to [`Self::context_dir`]; `"."` when `context` is
    /// unset (or equals `source`), preserving today's behaviour.
    pub fn build_subdir(&self) -> String {
        rel_within(self.context_dir(), self.build_source())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedSite {
    pub name: String,
    pub public: String,
    pub spa: bool,
    pub prefix: String,
    #[serde(default)]
    pub domain: Option<String>,
    /// Left out when empty, so a site without headers writes the table it always has.
    #[serde(default, skip_serializing_if = "HeadersConfig::is_empty")]
    pub headers: HeadersConfig,
    /// True when this site's content is BUILT server-side (a `[sites.<name>]` with
    /// `build = "..."`) rather than copied from a committed `public` dir. The build
    /// orchestrator fills the served slot from the build output; `assemble_sites`
    /// skips the committed-copy for it. Not part of the `_sites.json` routing wire
    /// shape (it's a build-time concern), so it is skipped when serializing.
    #[serde(default, skip)]
    pub built: bool,
    /// True when `public` is the project folder because nothing named one: it is served without
    /// its dotfiles, which nobody said to publish. Build-time only, like [`Self::built`].
    #[serde(default, skip)]
    pub unnamed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProjectConfig;

    #[test]
    fn site_build_strategy_resolves_and_marks_resolved_site() {
        // A built site: `build = "trunk"` resolves to Trunk; `source` is the build dir;
        // `public` is omitted (legal only for a built site → `None`, not defaulted to ".").
        let cfg: ProjectConfig =
            toml::from_str("[sites.app]\nsource = \"./web\"\nbuild = \"trunk\"\n").unwrap();
        let site = &cfg.sites["app"];
        assert_eq!(site.build_strategy().unwrap(), Some(SiteBuild::Trunk));
        assert_eq!(site.build_source(), "./web");
        assert_eq!(
            site.public, None,
            "omitted `public` must be None, never defaulted to \".\""
        );
        // resolved_sites carries the `built` flag so assemble_sites skips its copy.
        let resolved = cfg.resolved_sites();
        let app = resolved.iter().find(|s| s.name == "app").unwrap();
        assert!(app.built);

        // A committed site: no `build` → None, not built; `public` is carried as Some.
        let cfg: ProjectConfig = toml::from_str("[sites.docs]\npublic = \"./docs\"\n").unwrap();
        assert_eq!(cfg.sites["docs"].build_strategy().unwrap(), None);
        assert_eq!(cfg.sites["docs"].public.as_deref(), Some("./docs"));
        assert!(!cfg.resolved_sites().iter().any(|s| s.built));

        // An unknown strategy is rejected (typo → never ship un-built source).
        let cfg: ProjectConfig =
            toml::from_str("[sites.app]\nsource = \"./web\"\nbuild = \"webpack\"\n").unwrap();
        assert!(cfg.sites["app"].build_strategy().is_err());

        // `build` defaults `source` to the project root when omitted.
        let cfg: ProjectConfig = toml::from_str("[sites.app]\nbuild = \"trunk\"\n").unwrap();
        assert_eq!(cfg.sites["app"].build_source(), ".");

        // The `built` flag is NOT serialized into the _sites.json routing wire shape.
        let json = serde_json::to_string(&cfg.resolved_sites()).unwrap();
        assert!(!json.contains("built"));
    }
}
