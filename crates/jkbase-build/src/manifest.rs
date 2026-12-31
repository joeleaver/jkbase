//! Intake validation of the uploaded `jkbase.toml` and the tenant-named paths it carries.
//! The manifest is fully attacker-controlled (all tenants untrusted), so every name and path
//! is confined before anything reads, mounts, or serves it.

use anyhow::{Context, Result, bail, ensure};
use jkbase_common::config::{Builder, EgressPolicy, ProjectConfig};
use jkbase_orch::build_vm::is_safe_cmdline_path;
use std::path::{Path, PathBuf};

/// Max build targets (functions + servers) per build — bounds the fan-out so a
/// hostile manifest can't launch an unbounded number of metered build VMs.
const MAX_TARGETS: usize = 64;

/// Resolve a tenant-named directory (`source`, `context`, a site's `public`) inside the
/// unpacked source tree, REFUSING one that resolves outside it.
///
/// `path_ok` rejects `..`/absolute STRINGS, but the uploaded tar is tenant-controlled and
/// `unpack_tar_gz` recreates symlinks verbatim — so `app -> /var/jkbase` passes every string
/// check and then `is_dir()`, `read_dir`, `mkfs.ext4 -d` and the site copy all FOLLOW it,
/// pulling host files into the build image, the shipped app layer, or served site content.
/// Same discipline as [`stage_db_file`], which closed this for `[database]` files.
/// `Ok(None)` when it simply isn't there (the caller's own "not found" handling applies);
/// `Err` when it resolves OUTSIDE the tree.
pub(super) fn resolve_in_source(src_dir: &Path, rel: &str, what: &str) -> Result<Option<PathBuf>> {
    let base = src_dir
        .canonicalize()
        .context("canonicalize project source dir")?;
    let Ok(dir) = base.join(rel).canonicalize() else {
        return Ok(None);
    };
    ensure!(
        dir.starts_with(&base),
        "{what} {rel:?} resolves outside the project tree (symlink?) — refusing"
    );
    Ok(Some(dir))
}

/// Stage (hard-link) a tenant-named `[database]` file (`schema`/`rules`) from the uploaded source tree
/// into the host-controlled `_database/` staging dir — **symlink-safe**. The source tar is
/// tenant-controlled and `unpack_tar_gz` preserves symlinks, while staging by path follows
/// them, so a `schema.rhype` (or a symlinked parent component) pointing at a host path would
/// otherwise exfiltrate an arbitrary HOST file (e.g. /etc/passwd, another tenant's tree)
/// into the guest-readable metadata image. `path_ok` already rejected `..`/absolute STRINGS;
/// this closes the symlink hole by canonicalizing the resolved source and requiring it to
/// stay inside the project tree (and be a regular file). Mirrors the symlink-skipping
/// discipline `assemble_sites`/`ops::link_tree` already use for committed site content.
pub(super) fn stage_db_file(
    c: &mut impl super::workspace::Charge,
    src_dir: &Path,
    rel: &str,
    dest: &Path,
) -> Result<()> {
    let base = src_dir
        .canonicalize()
        .context("canonicalize project source dir")?;
    let src = base
        .join(rel)
        .canonicalize()
        .with_context(|| format!("resolve [database] file {rel:?}"))?;
    ensure!(
        src.starts_with(&base),
        "[database] file {rel:?} resolves outside the project tree (symlink?) — refusing"
    );
    ensure!(
        src.is_file(),
        "[database] file {rel:?} is not a regular file"
    );
    // Linked from the unpacked upload, held by the job (whose trees are known canonically).
    super::workspace::ops::link_held(c, &src, dest)
        .with_context(|| format!("stage DB file {rel:?}"))
}

/// Reject manifest-supplied names and paths that could escape the build/deploy
/// tree. The uploaded `jkbase.toml` is fully attacker-controlled (all tenants
/// untrusted): target/site NAMES become filesystem dest paths
/// (`_functions/{name}.wasm`, `_servers/{name}.tar.gz`, `_site_{name}/`), and
/// source/public PATHS are joined onto the unpacked source root. A `..`, an
/// absolute path, or a `/`-bearing name would let a tenant read arbitrary
/// host files into the build VM or write artifacts into another tenant's tree.
pub(super) fn validate_manifest(config: &ProjectConfig) -> Result<()> {
    let target_count = config.functions.len() + config.servers.len();
    if target_count > MAX_TARGETS {
        bail!("too many build targets ({target_count}); max {MAX_TARGETS} functions + servers");
    }

    fn name_ok(n: &str) -> bool {
        !n.is_empty()
            && n.len() <= 64
            && n.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }
    // A relative path with no `..`, no root, no Windows prefix — confined to root.
    fn path_ok(p: &str) -> bool {
        let path = Path::new(p);
        !path.is_absolute()
            && !path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
    }

    for (kind, name) in config
        .functions
        .keys()
        .map(|n| ("function", n))
        .chain(config.servers.keys().map(|n| ("server", n)))
        .chain(config.sites.keys().map(|n| ("site", n)))
    {
        if !name_ok(name) {
            bail!("invalid {kind} name {name:?}: must be 1-64 chars of [A-Za-z0-9_-]");
        }
    }
    // `[*.headers]` first, named as the tenant wrote them: the table check below would refuse
    // them too, but calls `[hosting]` the site "default".
    let hosting_headers = config.hosting.as_ref().map(|h| &h.headers);
    if hosting_headers.is_some_and(|h| !h.is_empty()) && !config.sites.is_empty() {
        bail!(
            "[hosting.headers] has no effect beside [sites.*]; set them in [sites.<name>.headers]"
        );
    }
    let headers = hosting_headers
        .map(|h| ("hosting.headers".to_string(), h))
        .into_iter()
        .chain((config.sites.iter()).map(|(n, s)| (format!("sites.{n}.headers"), &s.headers)));
    for (table, headers) in headers {
        if let Err(why) = jkbase_routing::headers::HeaderRules::new(headers) {
            bail!("[{table}] {why}");
        }
    }
    // The routing tables this manifest becomes must pass the strict parse the host applies to
    // them (`jkbase_routing::tables`: entry counts, size, site names), checked on the exact JSON
    // `assemble` writes so the two can't drift. Otherwise a manifest with too many `[sites.*]`
    // would build, ship, and then have its tables refused — every site gone.
    if let Some(json) = config.sites_json() {
        jkbase_routing::tables::parse_sites(json.as_bytes())
            .map_err(|e| anyhow::anyhow!("[sites] refused: {e}"))?;
    }
    if let Some(json) = config.routes_json() {
        jkbase_routing::tables::parse_routes(json.as_bytes())
            .map_err(|e| anyhow::anyhow!("[routes] refused: {e}"))?;
    }
    for (name, f) in &config.functions {
        if !path_ok(&f.source) {
            bail!(
                "function '{name}' source {:?} must be a relative path inside the project (no '..' or absolute)",
                f.source
            );
        }
        crate::build_cache::validate_exclude(&format!("function '{name}'"), &f.exclude, ".")?;
        // `egress = []` is ambiguous: [] and `false` are identical for the PUBLIC zone, but
        // an author writing [] to mean "deny everything incl. own-stuff" would be surprised
        // that own-stuff still works. Make it un-writable rather than silently alias it to
        // `false` (design §3 edge case). Point them at the explicit spelling.
        if matches!(&f.egress, Some(EgressPolicy::Allowlist(a)) if a.is_empty()) {
            bail!(
                "function '{name}' has `egress = []` (empty allowlist); use `egress = false` to deny all public egress, or list the allowed hosts"
            );
        }
    }
    if matches!(
        config.hosting.as_ref().and_then(|h| h.function_egress.as_ref()),
        Some(EgressPolicy::Allowlist(a)) if a.is_empty()
    ) {
        bail!(
            "[hosting] function_egress = [] (empty allowlist); use `false` to sandbox every function, or list the allowed hosts"
        );
    }
    // The `source` of a target must live INSIDE its build `context` — otherwise the
    // wider mount wouldn't contain the source subdir the build runs in. `context`
    // defaults to `source`, so an unset `context` (source == context) trivially holds.
    // Both strings are already individually `path_ok`-checked by the caller (no
    // `..`/absolute escapes); this is purely the containment relation.
    fn source_within_context(context: &str, source: &str) -> bool {
        let c = context.trim_start_matches("./").trim_end_matches('/');
        let s = source.trim_start_matches("./").trim_end_matches('/');
        c.is_empty() || c == "." || s == c || s.starts_with(&format!("{c}/"))
    }
    for (name, s) in &config.servers {
        let sd = s.source_dir();
        if !path_ok(sd) {
            bail!(
                "server '{name}' source {sd:?} must be a relative path inside the project (no '..' or absolute)"
            );
        }
        let ctx = s.context_dir();
        if !path_ok(ctx) {
            bail!(
                "server '{name}' context {ctx:?} must be a relative path inside the project (no '..' or absolute)"
            );
        }
        if !source_within_context(ctx, sd) {
            bail!("server '{name}' source {sd:?} must be inside its build context {ctx:?}");
        }
        // When `context` widens the mount, `source`-within-`context` rides the kernel
        // cmdline as `jkbase.build_subdir=`. `path_ok` permits chars the cmdline guard
        // rejects (e.g. a space), and the emitter would then SILENTLY drop the token and
        // build at the context root — fail loud at deploy instead. (No-op for the common
        // `build_subdir == "."`, so a plain non-monorepo source is unaffected.)
        let bs = s.build_subdir();
        if bs != "." && !is_safe_cmdline_path(&bs) {
            bail!(
                "server '{name}' source {sd:?} within context {ctx:?} yields a build subdir {bs:?} with characters that can't be passed to the build VM — use only [A-Za-z0-9._/-]"
            );
        }
        crate::build_cache::validate_exclude(&format!("server '{name}'"), &s.exclude, &bs)?;
        // builder = auto|dockerfile, and (for dockerfile) language/dockerfile coherence.
        s.validate(name)?;
        // The Dockerfile must live inside the project tree (it becomes a /src path).
        if s.builder()? == Builder::Dockerfile {
            let df = s.dockerfile_path();
            if !path_ok(&df) {
                bail!(
                    "server '{name}' dockerfile {df:?} must be a relative path inside the project (no '..' or absolute)"
                );
            }
        }
    }
    for (name, site) in &config.sites {
        // `build = "..."` resolves (reject a typo'd strategy that would otherwise ship
        // un-built source as static content).
        let build = site
            .build_strategy()
            .with_context(|| format!("site '{name}' build strategy"))?;
        if build.is_some() {
            // A BUILT site: its `source` (not `public`) must be a safe relative path,
            // and (when set) its `context` must be safe and contain that source.
            let src = site.build_source();
            if !path_ok(src) {
                bail!(
                    "site '{name}' source {src:?} must be a relative path inside the project (no '..' or absolute)"
                );
            }
            let ctx = site.context_dir();
            if !path_ok(ctx) {
                bail!(
                    "site '{name}' context {ctx:?} must be a relative path inside the project (no '..' or absolute)"
                );
            }
            if !source_within_context(ctx, src) {
                bail!("site '{name}' source {src:?} must be inside its build context {ctx:?}");
            }
            // Same as servers: a `context`-derived build subdir must be cmdline-safe so
            // the `jkbase.build_subdir=` token isn't silently dropped (→ build at the
            // context root). No-op when `build_subdir == "."` (no `context` widening).
            let bs = site.build_subdir();
            if bs != "." && !is_safe_cmdline_path(&bs) {
                bail!(
                    "site '{name}' source {src:?} within context {ctx:?} yields a build subdir {bs:?} with characters that can't be passed to the build VM — use only [A-Za-z0-9._/-]"
                );
            }
            crate::build_cache::validate_exclude(&format!("site '{name}'"), &site.exclude, &bs)?;
        } else {
            // A COMMITTED site: `public` is REQUIRED. Omitting it must NOT silently
            // default to the project root — that would package the entire source tree
            // (Cargo/JS source, configs, …) as served site content, the exact footgun
            // resolved_sites' synthesize path guards against. Only a built site may omit
            // `public` (its slot is filled from the build output).
            let Some(public) = site.public.as_deref().filter(|p| !p.trim().is_empty()) else {
                bail!(
                    "site '{name}' must set `public` (the committed static directory) unless it sets `build`"
                );
            };
            if !path_ok(public) {
                bail!(
                    "site '{name}' public {public:?} must be a relative path inside the project (no '..' or absolute)"
                );
            }
        }
    }
    if let Some(public) = config.hosting.as_ref().and_then(|h| h.public.as_deref())
        && !path_ok(public)
    {
        bail!(
            "hosting public {public:?} must be a relative path inside the project (no '..' or absolute)"
        );
    }
    // Managed DB: the engine resolves (reject unknown) + a non-empty schema, and the
    // schema/rules paths are traversal-guarded — run_inner copies them host-side from
    // the source tree, so an unguarded `..`/absolute would read outside the project.
    if let Some(db) = &config.database {
        db.validate().context("[database] section")?;
        if !path_ok(&db.schema) {
            bail!(
                "[database] schema {:?} must be a relative path inside the project (no '..' or absolute)",
                db.schema
            );
        }
        if let Some(rules) = &db.rules
            && !path_ok(rules)
        {
            bail!(
                "[database] rules {:?} must be a relative path inside the project (no '..' or absolute)",
                rules
            );
        }
    }

    config.validate_volumes()?;

    // Raw L4 ingress ports: each `[l4.<name>]` resolves its proto (reject unknown), has a
    // non-zero `guest_port`, and — in v1 — is UDP (TCP rejected until the follow-on data
    // path lands). Fail-closed so a typo'd proto or an unbuilt transport aborts the deploy
    // rather than allocating a dead public port. See docs/managed-l4-udp-ingress-design.md.
    for (name, l4) in &config.l4 {
        l4.validate(name)
            .with_context(|| format!("[l4.{name}] section"))?;
    }

    // Managed mail (M4): a bad route or recipient pattern aborts the deploy rather than going
    // live as a project that silently takes no mail.
    if let Some(mail) = &config.mail {
        mail.validate().context("[mail] section")?;
    }

    // Slow storage tier: a bad bucket name, prefix or an oversized table refuses the deploy here,
    // before anything is built or committed (the set only moves at the commit point).
    if let Some(storage) = &config.storage {
        storage.validate().context("[storage] section")?;
    }

    // The managed DB is supervised in-VM under the reserved server name `rhypedb` and is
    // loopback-only / NEVER routed. Fence that name from tenant input on both axes,
    // fail-closed at deploy: (1) a tenant server/function/site named `rhypedb` would
    // collide with the DB in the agent's supervised set; (2) a tenant ROUTE targeting
    // `rhypedb` would make the agent proxy EXTERNAL traffic to 127.0.0.1:4200 — including
    // the DB's unauthenticated admin plane — defeating the never-routed invariant (the
    // agent resolves a route to ANY supervised server of that name).
    let reserved = jkbase_layer_plan::RHYPEDB_RUNTIME;
    for (kind, name) in config
        .functions
        .keys()
        .map(|n| ("function", n))
        .chain(config.servers.keys().map(|n| ("server", n)))
        .chain(config.sites.keys().map(|n| ("site", n)))
    {
        if name == reserved {
            bail!("{kind} name {name:?} is reserved for the managed database");
        }
    }
    for (pattern, target) in &config.routes {
        if target.name == reserved {
            bail!(
                "route {pattern:?} targets reserved name {reserved:?}: the managed database \
                 is loopback-only and cannot be routed"
            );
        }
    }
    Ok(())
}
