//! The `jkbase.toml` schema ([`ProjectConfig`]) and its resolution into the sidecar JSON the
//! deploy path bakes. Each target kind lives in its own module; everything is re-exported
//! here so `jkbase_common::config::*` paths are unchanged.

mod access;
mod database;
mod facts;
mod function;
mod headers;
mod l4;
mod mail;
mod server;
mod site;
mod storage;
mod volumes;

pub use access::{AccessClass, AccessMap};
pub use database::{DatabaseConfig, DatabaseEngine, DatabaseTier};
pub use facts::{
    DB_GATEWAY_HTTP_PORT, DB_GATEWAY_IP, DB_GATEWAY_WIRE_PORT, DbReachFacts, L4Facts, L4PortFact,
    PlatformEgress, VM_BRIDGE, on_vm_bridge,
};
pub use function::{EgressPolicy, FunctionConfig, ResolvedEgress, resolve_egress};
pub use headers::{HeaderSetting, HeadersConfig, MAX_HEADER_PATHS, MAX_HEADERS};
pub use l4::{L4PortConfig, L4Proto};
pub use mail::{MailConfig, MailEventsConfig, MailInboundConfig, fold_local, is_local_char};
pub use server::{Builder, HealthCheckConfig, ServerConfig, VolumeConfig, rel_within};
pub use site::{HostingConfig, ResolvedSite, SiteBuild, SiteConfig};
pub use storage::{
    MAX_KEY_LEN, MAX_SLOW_BUCKETS, MAX_SLOW_PREFIXES, MAX_SLOW_PREFIXES_PER_BUCKET, SlowSet,
    StorageConfig, is_valid_bucket_name, overlaps, refuse_slow_overlap, validate_slow_table,
};
pub use volumes::VolumesConfig;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub project: Option<ProjectMeta>,
    #[serde(default)]
    pub routes: HashMap<String, RouteTarget>,
    #[serde(default)]
    pub functions: HashMap<String, FunctionConfig>,
    #[serde(default)]
    pub servers: HashMap<String, ServerConfig>,
    pub hosting: Option<HostingConfig>,
    #[serde(default)]
    pub sites: HashMap<String, SiteConfig>,
    #[serde(default)]
    pub domains: Vec<String>,
    /// Connected-repo build trigger ([build.repo]) — used by git-push / webhooks.
    pub build: Option<BuildConfig>,
    /// `[database]` — a managed RhypeDB instance for this project. See
    /// `docs/managed-rhypedb-design.md`. v1 boots one rhypedb-server co-located in
    /// the project VM, reachable only by the project's own app/functions over
    /// loopback (no end-user identity yet).
    pub database: Option<DatabaseConfig>,
    /// `[volumes]` — the size of the data disk that holds every server's volumes.
    pub volumes: Option<VolumesConfig>,
    /// `[l4.<name>]` — raw L4 (UDP/TCP) ingress ports served behind the always-on host
    /// edge socket with scale-to-zero (the guest service still hibernates to zero and
    /// wakes on a return-routability-proven datagram). See
    /// `docs/managed-l4-udp-ingress-design.md`. Each entry is one public port the
    /// platform allocates for the project; the tenant declares only the loopback
    /// `guest_port` its service binds + the `proto`. The PUBLIC `external_port` and the
    /// in-VM transit port are HOST-asserted (tenant-unforgeable, ride the reserved
    /// channel), never authored here. v1 = UDP (TeamSpeak voice); TCP is a follow-on.
    #[serde(default)]
    pub l4: HashMap<String, L4PortConfig>,
    /// `[mail.*]` — managed mail for the app: `[mail.inbound]` delivers mail sent to the
    /// project's mail domains as a signed POST (docs/managed-mail-design.md §4(g)).
    pub mail: Option<MailConfig>,
    /// `[storage.*]` — how the project's buckets are kept: `[storage.slow]` names the key
    /// prefixes whose new writes go to the slow tier (docs/cold-storage-tier-design.md). Takes
    /// effect at the deploy's commit point, through the `_slow.json` sidecar. `[storage.public]`,
    /// `[storage.signed]` and `[storage.private]` say who may read a file ([`AccessMap`]), through
    /// `_access.json`.
    pub storage: Option<StorageConfig>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProjectMeta {
    pub name: Option<String>,
    /// Paths never part of a deployment, as globs relative to the project root (the
    /// `exclude` dialect: `*` stays within one path segment, `**` crosses them — `.env*`,
    /// `data`, `**/*.log`). The CLI leaves them out of the upload and the host drops them
    /// again on intake (git-push deploys included), so they are never uploaded, served,
    /// mounted in a build, or part of a build key. `jkbase.toml` is always kept. See
    /// [`crate::source_globs`].
    #[serde(default)]
    pub ignore: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BuildConfig {
    /// The git remote a push to which triggers a build of this project.
    pub repo: Option<RepoConfig>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RepoConfig {
    /// Git remote URL to build from on push.
    pub url: String,
    /// Branch to build (default `main`).
    #[serde(default = "default_branch")]
    pub branch: String,
}

fn default_branch() -> String {
    "main".to_string()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RouteTarget {
    pub service: String,
    pub name: String,
}


impl ProjectConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        Self::parse(&content).with_context(|| format!("failed to parse {}", path.display()))
    }

    /// Parse a `jkbase.toml`'s text.
    pub fn parse(content: &str) -> Result<Self> {
        Ok(toml::from_str(content)?)
    }

    pub fn find_and_load() -> Result<(Self, std::path::PathBuf)> {
        let mut dir = std::env::current_dir()?;
        loop {
            let candidate = dir.join("jkbase.toml");
            if candidate.exists() {
                let config = Self::load(&candidate)?;
                return Ok((config, candidate));
            }
            if !dir.pop() {
                anyhow::bail!("no jkbase.toml found in current directory or any parent");
            }
        }
    }

    pub fn resolved_sites(&self) -> Vec<ResolvedSite> {
        let mut sites = Vec::new();

        for (name, site) in &self.sites {
            sites.push(ResolvedSite {
                name: name.clone(),
                // A committed site always has `public` (enforced by validate_manifest at
                // intake); a built site ignores it, so `None` → "." is a harmless filler.
                public: site.public.clone().unwrap_or_else(|| ".".to_string()),
                spa: site.spa.unwrap_or(false),
                prefix: site.prefix.clone().unwrap_or_else(|| "/".to_string()),
                domain: site.domain.clone(),
                headers: site.headers.clone(),
                // A built site's served content comes from the build output, not a
                // committed `public` dir. Carry the flag so assemble_sites skips the
                // committed-copy and the static build fills the slot instead.
                built: site
                    .build
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|b| !b.is_empty()),
                unnamed: false,
            });
        }

        if sites.is_empty() {
            sites.extend(self.default_site());
        }

        // Sort by prefix length descending (longest match first)
        sites.sort_by_key(|s| std::cmp::Reverse(s.prefix.len()));
        sites
    }

    /// The one site of a project without `[sites.*]`: the folder `[hosting] public` names.
    /// Unnamed, it is the project folder itself, and only for a project that declares nothing
    /// else ([`Self::is_only_files`]): any other project's folder is its source code, which must
    /// be published by name or not at all.
    fn default_site(&self) -> Option<ResolvedSite> {
        let hosting = self.hosting.as_ref();
        let named = hosting.and_then(|h| h.public.clone());
        let unnamed = named.is_none();
        if unnamed && !self.is_only_files() {
            return None;
        }
        Some(ResolvedSite {
            name: "default".to_string(),
            public: named.unwrap_or_else(|| ".".to_string()),
            spa: hosting.and_then(|h| h.spa).unwrap_or(false),
            prefix: "/".to_string(),
            domain: None,
            headers: hosting.map(|h| h.headers.clone()).unwrap_or_default(),
            built: false,
            unnamed,
        })
    }

    /// Whether the project declares nothing that runs or serves besides static files. Every key
    /// is named here, so that a new one can't be added without deciding what it is.
    fn is_only_files(&self) -> bool {
        let Self {
            functions,
            servers,
            database,
            volumes,
            l4,
            mail,
            storage,
            // About the project or its static files.
            project: _,
            routes: _,
            hosting: _,
            sites: _,
            domains: _,
            build: _,
        } = self;
        functions.is_empty()
            && servers.is_empty()
            && l4.is_empty()
            && database.is_none()
            && volumes.is_none()
            && mail.is_none()
            && storage.is_none()
    }

    /// Whether nothing is served as files because no folder is named, where one may be expected:
    /// `[hosting]` is there, or no server is. A deploy that stops serving files says so by this.
    pub fn lacks_named_site(&self) -> bool {
        (self.hosting.is_some() || self.servers.is_empty()) && self.resolved_sites().is_empty()
    }

    /// True when the deploy serves more than one named site (so each site's
    /// content is packaged under its own `_site_<name>/` prefix rather than at
    /// the artifact root). The single synthesized `default` site is not "multi".
    pub fn is_multi_site(&self) -> bool {
        let sites = self.resolved_sites();
        sites.len() > 1 || sites.first().is_some_and(|s| s.name != "default")
    }

    /// `_routes.json` sidecar (explicit host route table), or `None`.
    pub fn routes_json(&self) -> Option<String> {
        if self.routes.is_empty() {
            return None;
        }
        serde_json::to_string_pretty(&self.routes).ok()
    }

    /// `_sites.json` sidecar (multi-site routing). Emitted only when the manifest
    /// declares explicit `[sites.*]` — the synthesized default site is implicit — or
    /// `[hosting.headers]`, which need the table to travel in. That `default` entry has no
    /// `_site_default/` folder (its files are the deployment root), so an agent that predates
    /// the headers drops it and serves the root as ever.
    pub fn sites_json(&self) -> Option<String> {
        let headers = self.hosting.as_ref().is_some_and(|h| !h.headers.is_empty());
        let sites = self.resolved_sites();
        if sites.is_empty() || self.sites.is_empty() && !headers {
            return None;
        }
        serde_json::to_string_pretty(&sites).ok()
    }

    /// `_domains.json` sidecar (legacy domain aliases), or `None`.
    pub fn domains_json(&self) -> Option<String> {
        if self.domains.is_empty() {
            return None;
        }
        serde_json::to_string_pretty(&self.domains).ok()
    }

    /// `_schedules.json` sidecar: the inline `schedule = "<cron>"` from each
    /// `[functions.<name>]`, as `[{function, cron}]`. `None` when none declared.
    pub fn schedules_json(&self) -> Option<String> {
        let mut scheds: Vec<_> = self
            .functions
            .iter()
            .filter_map(|(name, f)| f.schedule.as_ref().map(|c| (name.clone(), c.clone())))
            .collect();
        if scheds.is_empty() {
            return None;
        }
        // Stable output regardless of HashMap iteration order.
        scheds.sort();
        let json: Vec<_> = scheds
            .into_iter()
            .map(|(function, cron)| serde_json::json!({ "function": function, "cron": cron }))
            .collect();
        serde_json::to_string_pretty(&json).ok()
    }

    /// `_database.json` sidecar: the resolved managed-DB facts the host/agent need
    /// to provision + boot the DB — engine, schema path, rules path, and the parsed
    /// data-disk `size_mib` (the host sizes the RWO disk from it; `null`/absent → the
    /// platform default). `None` when no `[database]` is declared. The admin credential
    /// is NEVER in this sidecar: it is host-minted per deploy and delivered over the
    /// reserved metadata channel, never tenant-authored and never derived from
    /// `jkbase.toml`.
    pub fn database_json(&self) -> Option<String> {
        let db = self.database.as_ref()?;
        // Preflight `validate()` already rejects an unknown engine + a malformed size;
        // if either somehow doesn't resolve here, emit nothing (engine) or drop the
        // field (size) rather than a half-formed sidecar.
        let engine = match db.engine() {
            Ok(DatabaseEngine::Rhypedb) => "rhypedb",
            Err(_) => return None,
        };
        let tier = match db.tier() {
            Ok(DatabaseTier::Colocated) => "colocated",
            Ok(DatabaseTier::Dedicated) => "dedicated",
            Err(_) => return None,
        };
        serde_json::to_string_pretty(&serde_json::json!({
            "engine": engine,
            "schema": db.schema,
            "rules": db.rules,
            "size_mib": db.size_mib().ok().flatten(),
            "tier": tier,
        }))
        .ok()
    }

    /// Deploy preflight of `[volumes]`.
    pub fn validate_volumes(&self) -> Result<()> {
        let declared = self.servers.values().any(|s| !s.volumes.is_empty());
        self.volumes
            .as_ref()
            .map_or(Ok(()), |v| v.validate(declared))
    }

    /// `_volumes.json` sidecar: the parsed `size_mib` of `[volumes]`, which the host adds to the app
    /// VM's data disk. `None` when it isn't set (the platform default).
    pub fn volumes_json(&self) -> Option<String> {
        let size_mib = self.volumes.as_ref()?.size_mib().ok()?;
        serde_json::to_string_pretty(&serde_json::json!({ "size_mib": size_mib })).ok()
    }

    /// `_l4_ports.json` sidecar: the tenant's declared `[l4.*]` ports as
    /// `[{name, proto, guest_port}]`, sorted by name for stable output regardless of
    /// HashMap iteration order. The host reads this baked, tenant-unforgeable file at deploy
    /// to allocate each port's PUBLIC `external_port` + in-VM `agent_udp_port` — NEITHER of
    /// which is tenant-authored, and neither of which appears here (they ride the reserved
    /// `_l4.json` channel). `None` when no `[l4.*]` is declared. Preflight `validate` has
    /// already rejected an unknown proto, so a still-unresolvable entry is dropped rather
    /// than emitting a half-formed sidecar (mirrors [`Self::database_json`]).
    /// `_mail.json` sidecar: the validated `[mail]` section with recipient patterns folded.
    /// The inbound MX reads it back from the live deployment at RCPT time (so a rollback rolls
    /// the rules back). `None` when there's no `[mail.inbound]`.
    pub fn mail_json(&self) -> Option<String> {
        self.mail.as_ref()?.sidecar_json()
    }

    /// `_slow.json` sidecar: the validated `[storage.slow]` table as a [`SlowSet`]. Copied into
    /// the control store when the deploy commits; `None` (no sidecar) means nothing is slow.
    /// An invalid table is an error (see [`StorageConfig::slow_json`]).
    pub fn slow_json(&self) -> Result<Option<String>> {
        match &self.storage {
            Some(s) => s.slow_json(),
            None => Ok(None),
        }
    }

    /// `_access.json` sidecar: who may read the project's stored files, as an [`AccessMap`].
    /// `None` (no sidecar) means every key is private.
    pub fn access_json(&self) -> Result<Option<String>> {
        match &self.storage {
            Some(s) => s.access_json(),
            None => Ok(None),
        }
    }

    pub fn l4_json(&self) -> Option<String> {
        if self.l4.is_empty() {
            return None;
        }
        let mut ports: Vec<_> = self.l4.iter().collect();
        ports.sort_by(|a, b| a.0.cmp(b.0));
        let arr: Vec<_> = ports
            .into_iter()
            .filter_map(|(name, l4)| {
                let proto = l4.proto().ok()?;
                // Carry the RESOLVED per-port tunables (§3(b)/§3(d) — completeness M1): the host's
                // runtime relay reads them from here to size the per-flow idle timeout + the egress
                // amp ratio. Baked resolved (already clamped to bounds) so the sidecar is
                // self-describing and the reconcile loop needs no re-parse of the raw config.
                Some(serde_json::json!({
                    "name": name,
                    "proto": proto.as_str(),
                    "guest_port": l4.guest_port,
                    "idle_timeout": l4.idle_timeout_secs(),
                    "amp_k": l4.amp_k(),
                }))
            })
            .collect();
        if arr.is_empty() {
            return None;
        }
        serde_json::to_string_pretty(&arr).ok()
    }
}

/// Parse a short duration like `10s`, `2m`, or a bare number of seconds.
pub fn parse_duration_secs(s: &str) -> u64 {
    let s = s.trim();
    if let Some(num) = s.strip_suffix('s') {
        num.parse().unwrap_or(10)
    } else if let Some(num) = s.strip_suffix('m') {
        num.parse::<u64>().unwrap_or(1) * 60
    } else {
        s.parse().unwrap_or(10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_domain_round_trips_and_resolves() {
        let toml = r#"
            [project]
            name = "demo"
            [sites.docs]
            public = "./docs"
            domain = "docs"
            [sites.blog]
            public = "./blog"
            domain = "blog.example.com"
            spa = true
        "#;
        let cfg: ProjectConfig = toml::from_str(toml).unwrap();
        let sites = cfg.resolved_sites();
        let docs = sites.iter().find(|s| s.name == "docs").unwrap();
        assert_eq!(docs.domain.as_deref(), Some("docs"));
        let blog = sites.iter().find(|s| s.name == "blog").unwrap();
        assert_eq!(blog.domain.as_deref(), Some("blog.example.com"));
        assert!(blog.spa);

        // Round-trips through the _sites.json wire format.
        let json = serde_json::to_string(&sites).unwrap();
        let back: Vec<ResolvedSite> = serde_json::from_str(&json).unwrap();
        assert_eq!(back.len(), 2);
        assert!(back.iter().any(|s| s.domain.as_deref() == Some("docs")));
    }

    #[test]
    fn build_repo_block_parses_with_default_branch() {
        let cfg: ProjectConfig = toml::from_str(
            "[project]\nname = \"x\"\n[build.repo]\nurl = \"https://github.com/u/r.git\"\n",
        )
        .unwrap();
        let repo = cfg.build.unwrap().repo.unwrap();
        assert_eq!(repo.url, "https://github.com/u/r.git");
        assert_eq!(repo.branch, "main"); // defaulted
        // Explicit branch.
        let cfg2: ProjectConfig =
            toml::from_str("[build.repo]\nurl = \"u\"\nbranch = \"release\"\n").unwrap();
        assert_eq!(cfg2.build.unwrap().repo.unwrap().branch, "release");
        // No [build] block -> None.
        let bare: ProjectConfig = toml::from_str("[project]\nname = \"x\"\n").unwrap();
        assert!(bare.build.is_none());
    }

    #[test]
    fn server_app_without_hosting_has_no_default_static_site() {
        // A server app with NO [hosting]/[sites]: no static site is synthesized, so the
        // source tree is never packaged as a static image (the catch-all route sends
        // everything to the container).
        let server: ProjectConfig =
            toml::from_str("[project]\nname = \"app\"\n[servers.app]\nport = 3000\n").unwrap();
        assert!(
            server.resolved_sites().is_empty(),
            "server app gets no default static site"
        );
        assert!(!server.is_multi_site());
        assert!(server.sites_json().is_none());

        // A static-only deploy (no servers, no hosting) KEEPS the zero-config default:
        // serve the repo root.
        let static_only: ProjectConfig = toml::from_str("[project]\nname = \"s\"\n").unwrap();
        let sites = static_only.resolved_sites();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].public, ".");
        assert_eq!(sites[0].name, "default");

        // Explicit [hosting] always synthesizes the default site, even with servers
        // present (so existing www/console/forumall configs are unaffected).
        let with_hosting: ProjectConfig = toml::from_str(
            "[project]\nname = \"h\"\n[servers.app]\nport = 3000\n[hosting]\npublic = \"./public\"\n",
        )
        .unwrap();
        let sites = with_hosting.resolved_sites();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].public, "./public");
    }

    #[test]
    fn the_project_folder_is_a_site_only_when_named_or_nothing_else_is_declared() {
        // What is declared, and the folder that is served (`None`: no site).
        let cases = [
            ("", Some(".")),
            ("domains = [\"example.com\"]", Some(".")),
            ("[project]\nname = \"x\"\nignore = [\"a\"]", Some(".")),
            ("[build.repo]\nurl = \"u\"", Some(".")),
            ("[hosting]", Some(".")),
            ("[hosting]\nspa = true", Some(".")),
            ("[functions.f]\nsource = \"f\"", None),
            ("[servers.s]\nport = 3000", None),
            ("[database]\nschema = \"s.rhype\"", None),
            ("[volumes]\nsize = \"1GiB\"", None),
            ("[l4.voice]\nproto = \"udp\"\nguest_port = 9987", None),
            ("[mail.inbound]\nroute = \"/m\"\nrecipients = [\"*\"]", None),
            ("[storage.public]\nassets = [\"\"]", None),
        ];
        let folder = |toml: &str| {
            let cfg = ProjectConfig::parse(toml).unwrap_or_else(|e| panic!("{toml}: {e:#}"));
            let sites = cfg.resolved_sites();
            assert!(sites.len() < 2 && !cfg.is_multi_site(), "{toml}");
            sites.first().map(|s| (s.public.clone(), s.unnamed))
        };
        for (toml, want) in cases {
            let want = want.map(|w| (w.to_string(), true));
            assert_eq!(folder(toml), want, "{toml}");
            if want.is_some() {
                continue;
            }
            // `[hosting]` alone names no folder, whatever else it sets.
            for hosting in ["", "spa = true", "function_egress = false"] {
                let with = format!("{toml}\n[hosting]\n{hosting}\n");
                assert_eq!(folder(&with), None, "{with}");
                assert!(ProjectConfig::parse(&with).unwrap().lacks_named_site());
            }
            let headers = format!("{toml}\n[hosting.headers]\n\"X-A\" = \"b\"\n");
            let cfg = ProjectConfig::parse(&headers).unwrap();
            assert!(cfg.sites_json().is_none(), "no table of no sites: {toml}");
            // A named one is served beside anything, the project folder too.
            for public in [".", "./public"] {
                let with = format!("{toml}\n[hosting]\npublic = \"{public}\"\n");
                assert_eq!(folder(&with), Some((public.to_string(), false)), "{with}");
                assert!(!ProjectConfig::parse(&with).unwrap().lacks_named_site());
            }
        }
        let server = ProjectConfig::parse("[servers.s]\nport = 3000").unwrap();
        assert!(!server.lacks_named_site(), "never had one");
    }

    #[test]
    fn sidecars_emit_only_when_declared() {
        // Bare project: no routes/sites/domains/schedules → no sidecars.
        let bare: ProjectConfig = toml::from_str("[project]\nname = \"x\"\n").unwrap();
        assert!(bare.routes_json().is_none());
        assert!(bare.sites_json().is_none());
        assert!(bare.domains_json().is_none());
        assert!(bare.schedules_json().is_none());
        assert!(!bare.is_multi_site());

        let cfg: ProjectConfig = toml::from_str(
            r#"
            domains = ["alias.example.com"]
            [project]
            name = "demo"
            [routes."api.example.com"]
            service = "function"
            name = "api"
            [functions.api]
            source = "./functions/api"
            schedule = "*/5 * * * *"
            [functions.beat]
            source = "./functions/beat"
            schedule = "0 * * * *"
            [sites.docs]
            public = "./docs"
            "#,
        )
        .unwrap();

        assert!(cfg.is_multi_site());
        assert!(cfg.routes_json().unwrap().contains("api.example.com"));
        assert!(cfg.sites_json().unwrap().contains("docs"));
        assert!(cfg.domains_json().unwrap().contains("alias.example.com"));

        // Schedules are sorted by function name regardless of HashMap order.
        let sched = cfg.schedules_json().unwrap();
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&sched).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["function"], "api");
        assert_eq!(parsed[1]["function"], "beat");
    }

    #[test]
    fn l4_json_sidecar_emits_tenant_facts_only() {
        // No [l4.*] → no sidecar.
        let bare: ProjectConfig = toml::from_str("[project]\nname = \"x\"\n").unwrap();
        assert!(bare.l4_json().is_none());

        // Two ports emit name/proto/guest_port + resolved tunables, sorted by name, and NEVER a
        // host-asserted external_port/agent_udp_port.
        let cfg: ProjectConfig = toml::from_str(
            "[l4.voice]\nproto = \"udp\"\nguest_port = 9987\nidle_timeout = 120\namp_k = 2\n[l4.alt]\nproto = \"udp\"\nguest_port = 9988\n",
        )
        .unwrap();
        let j = cfg.l4_json().unwrap();
        assert!(!j.contains("external_port") && !j.contains("agent_udp_port"));
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        // Stable sort by name: "alt" before "voice".
        assert_eq!(arr[0]["name"], "alt");
        assert_eq!(arr[0]["proto"], "udp");
        assert_eq!(arr[0]["guest_port"], 9988);
        // "alt" omits tunables → resolved defaults (60s idle; amp clamp OFF = 0, W-econ).
        assert_eq!(arr[0]["idle_timeout"], 60);
        assert_eq!(arr[0]["amp_k"], 0);
        assert_eq!(arr[1]["name"], "voice");
        assert_eq!(arr[1]["guest_port"], 9987);
        // "voice" carries its declared (clamped) tunables.
        assert_eq!(arr[1]["idle_timeout"], 120);
        assert_eq!(arr[1]["amp_k"], 2);
    }
}
