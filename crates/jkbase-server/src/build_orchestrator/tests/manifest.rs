//! Intake validation of the tenant-controlled `jkbase.toml` and its paths.

use super::*;

#[test]
fn validate_rejects_unsafe_site_name() {
    // The multi-site `_site_<name>` copy uses the site KEY verbatim; validate_manifest's
    // name_ok gate (runs before assemble_sites) rejects any `/`-or-`..` key, so a
    // `../_functions` site cannot traverse into the host artifact dir.
    let cfg: ProjectConfig =
        toml::from_str("[sites.\"../_functions\"]\npublic = \"x\"\n").unwrap();
    let err = validate_manifest(&cfg).unwrap_err().to_string();
    assert!(err.contains("invalid site name"), "got: {err}");
}

#[test]
fn validate_manifest_refuses_a_bad_slow_table() {
    let ok: ProjectConfig =
        toml::from_str("[storage.slow]\narchive = [\"\"]\npw-assets = [\"raw/\"]\n").unwrap();
    validate_manifest(&ok).unwrap();
    for bad in [
        "[storage.slow]\nBAD = [\"\"]\n",
        "[storage.slow]\narchive = [\"raw\"]\n",
        "[storage.slow]\narchive = []\n",
    ] {
        let cfg: ProjectConfig = toml::from_str(bad).unwrap();
        let err = format!("{:#}", validate_manifest(&cfg).unwrap_err());
        assert!(err.contains("[storage"), "{bad:?} got: {err}");
    }
}

#[test]
fn validate_rejects_empty_egress_allowlist() {
    let fn_empty: ProjectConfig =
        toml::from_str("[functions.api]\nsource = \"api\"\negress = []\n").unwrap();
    let err = validate_manifest(&fn_empty).unwrap_err().to_string();
    assert!(err.contains("egress = []"), "got: {err}");

    let proj_empty: ProjectConfig =
        toml::from_str("[hosting]\nfunction_egress = []\n[functions.api]\nsource = \"api\"\n")
            .unwrap();
    assert!(
        validate_manifest(&proj_empty)
            .unwrap_err()
            .to_string()
            .contains("function_egress = []")
    );

    // A non-empty allowlist is fine.
    let ok: ProjectConfig =
        toml::from_str("[functions.api]\nsource = \"api\"\negress = [\"api.stripe.com\"]\n")
            .unwrap();
    assert!(validate_manifest(&ok).is_ok());
}

/// The uploaded tar is tenant-controlled and `unpack_tar_gz` recreates symlinks verbatim,
/// so a `source`/`context`/`public` that is a symlink OUT of the project tree would have
/// the host follow it — into the build image, the shipped app layer, or served site
/// content. Every tenant-named directory resolves inside the tree or the deploy fails.
#[test]
fn tenant_dirs_that_symlink_out_of_the_source_tree_are_refused() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("jkb-symlink-{nanos}"));
    let job = crate::build_orchestrator::workspace::JobDisk::for_test(&root.join("job"));
    let src = job.workspace().join("src");
    let outside = root.join("outside");
    std::fs::create_dir_all(src.join("app")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret"), b"host").unwrap();
    std::os::unix::fs::symlink(&outside, src.join("escape")).unwrap();
    std::os::unix::fs::symlink("app", src.join("inner")).unwrap();

    assert!(resolve_in_source(&src, "app", "x").unwrap().is_some());
    assert!(resolve_in_source(&src, "inner", "x").unwrap().is_some(), "an inner symlink is fine");
    assert!(resolve_in_source(&src, "nope", "x").unwrap().is_none(), "missing is not an escape");
    let err = resolve_in_source(&src, "escape", "site public dir").unwrap_err().to_string();
    assert!(err.contains("outside the project tree"), "{err}");

    // A committed site whose `public` escapes must fail the deploy, not publish /etc.
    let staged = job.staged();
    for toml in [
        "[project]\nname = \"x\"\n[hosting]\npublic = \"escape\"\n",
        "[project]\nname = \"x\"\n[sites.a]\npublic = \"escape\"\n[sites.b]\npublic = \"app\"\n",
    ] {
        let cfg: ProjectConfig = toml::from_str(toml).unwrap();
        let err = format!("{:#}", assemble_sites(&mut &*job, &cfg, &src, staged).unwrap_err());
        assert!(err.contains("outside the project tree"), "{toml}: {err}");
    }
    assert!(!staged.join("secret").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn validate_manifest_rejects_traversal_and_bad_names() {
    // Clean manifest passes.
    let ok: ProjectConfig = toml::from_str(
        "[functions.api]\nsource = \"./functions/api\"\n[servers.web]\nsource = \"server\"\nport = 80\n[sites.docs]\npublic = \"./public\"\n",
    )
    .unwrap();
    assert!(validate_manifest(&ok).is_ok());

    // Absolute source path → reject (would package host files into the VM).
    let abs: ProjectConfig = toml::from_str("[functions.api]\nsource = \"/etc\"\n").unwrap();
    assert!(validate_manifest(&abs).is_err());

    // Parent-dir traversal in a source path → reject.
    let dotdot: ProjectConfig =
        toml::from_str("[functions.api]\nsource = \"../../etc\"\n").unwrap();
    assert!(validate_manifest(&dotdot).is_err());

    // Traversal in a SERVER source dir → reject.
    let srv: ProjectConfig =
        toml::from_str("[servers.web]\nsource = \"../secrets\"\nport = 80\n").unwrap();
    assert!(validate_manifest(&srv).is_err());

    // Traversal in a site public path → reject.
    let site: ProjectConfig =
        toml::from_str("[sites.docs]\npublic = \"../../root\"\n").unwrap();
    assert!(validate_manifest(&site).is_err());

    // A COMMITTED site that OMITS `public` → reject. Without this guard the missing
    // `public` would default to the project root and silently serve the whole source
    // tree as site content (information disclosure on an all-tenants-untrusted host).
    let no_public: ProjectConfig =
        toml::from_str("[sites.docs]\nprefix = \"/docs\"\n").unwrap();
    let err = validate_manifest(&no_public).unwrap_err().to_string();
    assert!(err.contains("must set `public`"), "got: {err}");

    // A BUILT site is the ONLY one allowed to omit `public` (its slot is filled from
    // the build output) — must still pass.
    let built: ProjectConfig =
        toml::from_str("[sites.app]\nsource = \"./web\"\nbuild = \"trunk\"\n").unwrap();
    assert!(validate_manifest(&built).is_ok());

    // Name with a path separator → reject (would escape the staged dest).
    let badname: ProjectConfig =
        toml::from_str("[functions.\"../../evil\"]\nsource = \"./x\"\n").unwrap();
    assert!(validate_manifest(&badname).is_err());

    // hosting.public traversal → reject.
    let host: ProjectConfig = toml::from_str("[hosting]\npublic = \"../..\"\n").unwrap();
    assert!(validate_manifest(&host).is_err());
}

#[test]
fn validate_manifest_build_context_rules() {
    // Server: a wider context that CONTAINS the source → ok.
    let ok: ProjectConfig =
        toml::from_str("[servers.web]\nsource = \"crates/api\"\ncontext = \".\"\nport = 80\n")
            .unwrap();
    assert!(validate_manifest(&ok).is_ok());

    // Context = parent dir of source → ok.
    let nested: ProjectConfig =
        toml::from_str("[servers.web]\nsource = \"apps/api\"\ncontext = \"apps\"\nport = 80\n")
            .unwrap();
    assert!(validate_manifest(&nested).is_ok());

    // Source OUTSIDE the context (sibling, not contained) → reject.
    let outside: ProjectConfig = toml::from_str(
        "[servers.web]\nsource = \"services/api\"\ncontext = \"apps\"\nport = 80\n",
    )
    .unwrap();
    let err = validate_manifest(&outside).unwrap_err().to_string();
    assert!(
        err.contains("must be inside its build context"),
        "got: {err}"
    );

    // `..` escape in context → reject.
    let escape: ProjectConfig =
        toml::from_str("[servers.web]\nsource = \"api\"\ncontext = \"../..\"\nport = 80\n")
            .unwrap();
    assert!(validate_manifest(&escape).is_err());

    // Absolute context → reject.
    let abs: ProjectConfig =
        toml::from_str("[servers.web]\nsource = \"api\"\ncontext = \"/etc\"\nport = 80\n")
            .unwrap();
    assert!(validate_manifest(&abs).is_err());

    // Built SITE with a containing context → ok; sibling context → reject.
    let site_ok: ProjectConfig =
        toml::from_str("[sites.app]\nsource = \"web\"\ncontext = \".\"\nbuild = \"trunk\"\n")
            .unwrap();
    assert!(validate_manifest(&site_ok).is_ok());
    let site_bad: ProjectConfig = toml::from_str(
        "[sites.app]\nsource = \"frontend/web\"\ncontext = \"backend\"\nbuild = \"trunk\"\n",
    )
    .unwrap();
    assert!(validate_manifest(&site_bad).is_err());

    // A `context`-derived build subdir with a cmdline-unsafe char (a space) →
    // reject at deploy. `path_ok` alone would PASS this (it permits spaces), but
    // the `jkbase.build_subdir=` emitter would then silently drop the token and
    // build at the context root. Guard so the failure is a clear deploy error.
    let spacey: ProjectConfig =
        toml::from_str("[servers.web]\nsource = \"my app\"\ncontext = \".\"\nport = 80\n")
            .unwrap();
    let err = validate_manifest(&spacey).unwrap_err().to_string();
    assert!(
        err.contains("can't be passed to the build VM"),
        "got: {err}"
    );
    // …but the SAME spacey source with NO `context` is unchanged (build_subdir is
    // ".", no token emitted) — today's behaviour must still validate.
    let spacey_ok: ProjectConfig =
        toml::from_str("[servers.web]\nsource = \"my app\"\nport = 80\n").unwrap();
    assert!(validate_manifest(&spacey_ok).is_ok());
}

#[test]
fn validate_manifest_reserves_managed_db_name_and_route() {
    // A tenant ROUTE targeting the managed DB's reserved name would make the agent
    // proxy EXTERNAL traffic to the loopback-only DB (incl. its unauthenticated admin
    // plane) — reject at deploy.
    let routed: ProjectConfig = toml::from_str(
        "[database]\nschema = \"s.rhype\"\n[routes.\"/db\"]\nservice = \"server\"\nname = \"rhypedb\"\n",
    )
    .unwrap();
    let err = validate_manifest(&routed).unwrap_err().to_string();
    assert!(err.contains("reserved"), "got: {err}");

    // The reserved name is also fenced from server/site/function names (a collision
    // with the DB in the agent's supervised set).
    for sec in [
        "[servers.rhypedb]\nsource = \"./s\"\nport = 80\n",
        "[sites.rhypedb]\npublic = \"./s\"\n",
        "[functions.rhypedb]\nsource = \"./f\"\n",
    ] {
        let c: ProjectConfig = toml::from_str(sec).unwrap();
        assert!(
            validate_manifest(&c).is_err(),
            "must reserve `rhypedb` in: {sec}"
        );
    }

    // A normal route + normal names still pass.
    let ok: ProjectConfig = toml::from_str(
        "[servers.api]\nsource = \"./a\"\nport = 80\n[routes.\"/\"]\nservice = \"server\"\nname = \"api\"\n",
    )
    .unwrap();
    assert!(validate_manifest(&ok).is_ok());
}

#[test]
fn stage_db_file_refuses_symlink_escape() {
    // The uploaded source tar is tenant-controlled and preserves symlinks; a symlinked
    // schema/rules pointing at a host path must NOT be copied into the staged artifact
    // (which is baked into the guest-readable metadata image).
    let tmp = std::env::temp_dir().join(format!("jkb-stagedb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let job = crate::build_orchestrator::workspace::JobDisk::for_test(&tmp.join("job"));
    let src = job.workspace().join("src");
    let out = job.staged().to_path_buf();
    std::fs::create_dir_all(&src).unwrap();
    // A host secret OUTSIDE the project tree.
    let secret = tmp.join("host-secret");
    std::fs::write(&secret, b"TOPSECRET").unwrap();

    // schema.rhype is a symlink escaping the project tree → refused, nothing staged.
    std::os::unix::fs::symlink(&secret, src.join("schema.rhype")).unwrap();
    let dest = out.join("schema.rhype");
    assert!(stage_db_file(&mut &*job, &src, "schema.rhype", &dest).is_err());
    assert!(!dest.exists(), "host secret must not be staged");

    // A regular in-tree file → linked fine.
    std::fs::write(src.join("ok.rhype"), b"type User { name: String }").unwrap();
    let dest_ok = out.join("ok.rhype");
    stage_db_file(&mut &*job, &src, "ok.rhype", &dest_ok).unwrap();
    assert_eq!(
        std::fs::read(&dest_ok).unwrap(),
        b"type User { name: String }"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

/// Intake holds `[sites]` / `[routes]` to the routing crate's strict table rules, so a
/// manifest that would build and then have its tables refused (every site gone) never builds.
#[test]
fn validate_refuses_tables_the_routing_parser_refuses() {
    let max = jkbase_routing::tables::MAX_SITES;
    let sites = |n: usize| {
        (0..n)
            .map(|i| format!("[sites.s{i}]\npublic = \"s{i}\"\nprefix = \"/s{i}\"\n"))
            .collect::<String>()
    };
    let crowded: ProjectConfig = toml::from_str(&sites(max + 1)).unwrap();
    let err = format!("{:#}", validate_manifest(&crowded).unwrap_err());
    assert!(
        err.contains("[sites] refused") && err.contains("257"),
        "got: {err}"
    );

    let routes: String = (0..=jkbase_routing::tables::MAX_ROUTES)
        .map(|i| format!("\"/r{i}\" = {{ service = \"server\", name = \"web\" }}\n"))
        .collect();
    let crowded: ProjectConfig = toml::from_str(&format!("[routes]\n{routes}")).unwrap();
    let err = format!("{:#}", validate_manifest(&crowded).unwrap_err());
    assert!(err.contains("[routes] refused"), "got: {err}");

    // A dotted site name is refused by the name gate before it ever reaches a table.
    let dotted: ProjectConfig = toml::from_str("[sites.\"docs.v2\"]\npublic = \"d\"\n").unwrap();
    let err = validate_manifest(&dotted).unwrap_err().to_string();
    assert!(err.contains("invalid site name"), "got: {err}");
}

/// An accepted manifest's tables round-trip through the strict parser whole: at the site
/// limit, with routes, the JSON `assemble` writes parses back to what was declared.
#[test]
fn an_accepted_manifest_round_trips_through_the_routing_parser() {
    let max = jkbase_routing::tables::MAX_SITES;
    let mut toml_src: String = (0..max)
        .map(|i| format!("[sites._s-{i}]\npublic = \"s{i}\"\nprefix = \"/s{i}\"\n"))
        .collect();
    toml_src.push_str("[routes]\n\"/api/*\" = { service = \"server\", name = \"api\" }\n");
    toml_src.push_str("\"/fn\" = { service = \"function\", name = \"f\" }\n");
    let cfg: ProjectConfig = toml::from_str(&toml_src).unwrap();
    validate_manifest(&cfg).unwrap();

    let sites = jkbase_routing::tables::parse_sites(cfg.sites_json().unwrap().as_bytes()).unwrap();
    assert_eq!(sites.len(), max);
    let mut names: Vec<_> = sites.iter().map(|s| s.name.clone()).collect();
    names.sort();
    let mut want: Vec<_> = cfg.sites.keys().cloned().collect();
    want.sort();
    assert_eq!(names, want);
    let s7 = sites.iter().find(|s| s.name == "_s-7").unwrap();
    assert_eq!(s7.prefix, "/s7");

    let routes =
        jkbase_routing::tables::parse_routes(cfg.routes_json().unwrap().as_bytes()).unwrap();
    let got: Vec<_> = routes
        .iter()
        .map(|r| (r.prefix.as_str(), r.name.as_str(), r.kind))
        .collect();
    use jkbase_routing::RouteKind::{Function, Server};
    assert_eq!(got, [("/api/*", "api", Server), ("/fn", "f", Function)]);
}

/// `[*.headers]`: a header jkbase sets itself refuses the deploy, naming the table and header.
#[test]
fn validate_manifest_checks_site_headers() {
    let check = |toml: &str| validate_manifest(&ProjectConfig::parse(toml).unwrap());
    let site = "[sites.play]\npublic = \"p\"\n[sites.play.headers]\n";
    check(&format!(
        "{site}\"Cross-Origin-Opener-Policy\" = \"same-origin\"\n\
         [sites.play.headers.\"/embed/*\"]\n\"Cross-Origin-Resource-Policy\" = \"cross-origin\"\n"
    ))
    .unwrap();
    let err = check(&format!("{site}Cache-Control = \"no-store\"\n"))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("[sites.play.headers]") && err.contains("Cache-Control"),
        "{err}"
    );

    let hosting = "[hosting]\npublic = \"p\"\n[hosting.headers]\n";
    check(&format!("{hosting}X-A = \"1\"\n")).unwrap();
    let err = check(&format!("{hosting}Set-Cookie = \"a=b\"\n"))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("[hosting.headers]") && err.contains("Set-Cookie"),
        "{err}"
    );
    // `[hosting]` isn't a site beside `[sites.*]`, so its headers would silently do nothing.
    let err = check(&format!(
        "{hosting}X-A = \"1\"\n[sites.b]\npublic = \"b\"\n"
    ))
    .unwrap_err();
    assert!(
        err.to_string().contains("[hosting.headers] has no effect"),
        "{err}"
    );
}
