//! Target enumeration, kind names, tags and sanitizing.

use super::*;

#[test]
fn enumerate_and_assemble_are_deterministic() {
    let cfg: ProjectConfig = toml::from_str(
        r#"
            [functions.zeta]
            source = "./fns/zeta"
            [functions.alpha]
            source = "./fns/alpha"
            language = "rust"
            [servers.web]
            source = "./server"
            port = 8080
            [sites.docs]
            public = "./docs"
            "#,
    )
    .unwrap();

    let specs = enumerate_targets(&cfg);
    // functions sort before servers (kind name), then by name.
    let order: Vec<_> = specs.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(order, vec!["alpha", "zeta", "web"]);
    assert_eq!(specs[0].language.as_deref(), Some("rust"));
    assert_eq!(specs[2].kind, TargetKind::Server);
    // No `context` set → context is the source, build at its root (regression guard
    // for the default path: identical to the pre-`context` single-subdir mount).
    assert_eq!(specs[2].context_subdir, "./server");
    assert_eq!(specs[2].build_subdir, ".");
    // Buildpack (auto) servers carry no dockerfile.
    assert_eq!(specs[2].builder, Builder::Auto);
    assert!(specs[2].dockerfile.is_none());
}

#[test]
fn enumerate_built_site_emits_static_target() {
    // A `[sites.<name>]` with `build = "trunk"` enumerates a Static target whose
    // source is the site's `source`, language "trunk", no dockerfile.
    let cfg: ProjectConfig = toml::from_str(
        r#"
            [sites.app]
            source = "./web"
            build = "trunk"
            "#,
    )
    .unwrap();
    let specs = enumerate_targets(&cfg);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].kind, TargetKind::Static);
    assert_eq!(specs[0].name, "app");
    assert_eq!(specs[0].context_subdir, "./web");
    assert_eq!(specs[0].build_subdir, ".");
    assert_eq!(specs[0].language.as_deref(), Some("trunk"));
    assert_eq!(specs[0].builder, Builder::Auto);
    assert!(specs[0].dockerfile.is_none());

    // A COMMITTED site (no `build`) enumerates NO build target — it's copied
    // from source by assemble_sites, unchanged.
    let committed: ProjectConfig =
        toml::from_str("[sites.docs]\npublic = \"./docs\"\n").unwrap();
    assert!(enumerate_targets(&committed).is_empty());
}

#[test]
fn static_target_kind_name_and_static_tarball_contract() {
    assert_eq!(kind_name(TargetKind::Static), "static");
    // The host reads the lifecycle's static export by this fixed name.
    assert_eq!(jkbuild_types::out::STATIC_TARBALL, "/static.tar.gz");
}

#[test]
fn enumerate_targets_threads_context_and_build_subdir() {
    // A monorepo server: `context = "."`, `source = "crates/api"` → mount root,
    // build in crates/api. The default-path targets keep build_subdir ".".
    let cfg: ProjectConfig = toml::from_str(
        "[servers.api]\nsource = \"crates/api\"\ncontext = \".\"\nport = 3000\n[servers.plain]\nsource = \"svc\"\nport = 3001\n",
    )
    .unwrap();
    let specs = enumerate_targets(&cfg);
    let api = specs.iter().find(|s| s.name == "api").unwrap();
    assert_eq!(api.context_subdir, ".");
    assert_eq!(api.build_subdir, "crates/api");
    let plain = specs.iter().find(|s| s.name == "plain").unwrap();
    assert_eq!(plain.context_subdir, "svc");
    assert_eq!(plain.build_subdir, "."); // unset context → identical to today

    // Built site with a wider context.
    let site_cfg: ProjectConfig =
        toml::from_str("[sites.app]\nsource = \"web\"\ncontext = \".\"\nbuild = \"trunk\"\n")
            .unwrap();
    let s = &enumerate_targets(&site_cfg)[0];
    assert_eq!(s.context_subdir, ".");
    assert_eq!(s.build_subdir, "web");
}

#[test]
fn sanitize_strips_specials() {
    assert_eq!(sanitize("My_Func.01"), "my-func-01");
    assert_eq!(sanitize("--a--"), "a");
}
