//! Non-build artifacts: sidecars, site content links, and `[project] ignore` on intake.

use super::*;
use crate::build_orchestrator::workspace::{JobDisk, ops};

#[test]
fn sidecars_written_only_when_present() {
    let job = JobDisk::for_test(&scratch_dir("jkb-asm"));
    let dir = job.staged();
    let cfg: ProjectConfig =
        toml::from_str("[routes.\"a.example.com\"]\nservice = \"function\"\nname = \"api\"\n")
            .unwrap();
    write_sidecars(&mut &*job, dir, &render_sidecars(&cfg).unwrap()).unwrap();
    assert!(dir.join("_routes.json").exists());
    assert!(!dir.join("_sites.json").exists());
    assert!(!dir.join("_schedules.json").exists());
    assert!(!dir.join("_slow.json").exists());
    assert!(!dir.join("_access.json").exists());
}

#[test]
fn slow_sidecar_carries_the_validated_set() {
    let job = JobDisk::for_test(&scratch_dir("jkb-slow"));
    let dir = job.staged();
    let cfg: ProjectConfig =
        toml::from_str("[storage.slow]\npw-assets = [\"raw/\"]\n").unwrap();
    write_sidecars(&mut &*job, dir, &render_sidecars(&cfg).unwrap()).unwrap();
    let set = jkbase_common::config::SlowSet::from_sidecar(
        &std::fs::read(dir.join("_slow.json")).unwrap(),
    )
    .unwrap();
    assert!(set.is_slow("pw-assets", "raw/a"));
    assert!(!set.is_slow("pw-assets", "a"));
}

#[test]
fn access_sidecar_carries_the_validated_map() {
    use jkbase_common::config::{AccessClass, AccessMap};
    let of = |toml: &str| render_sidecars(&toml::from_str::<ProjectConfig>(toml).unwrap());
    let sidecars =
        of("[storage.public]\nassets = [\"\"]\n[storage.private]\nassets = [\"drafts/\"]\n")
            .unwrap();
    let (_, bytes) = sidecars
        .iter()
        .find(|(p, _)| p == Path::new("_access.json"))
        .unwrap();
    let map = AccessMap::from_sidecar(bytes).unwrap();
    assert_eq!(map.class("assets", "a"), AccessClass::Public);
    assert_eq!(map.class("assets", "drafts/a"), AccessClass::Private);
    assert!(
        of("[storage.slow]\nassets = [\"raw/\"]\n[storage.public]\nassets = [\"\"]\n").is_err()
    );
}

#[test]
fn sidecars_stamp_resolved_function_egress() {
    let job = JobDisk::for_test(&scratch_dir("jkb-fnegress"));
    let dir = job.staged();
    // Project ceiling = allowlist; one fn narrows (intersect), one omits (=ceiling),
    // one sandboxes. Verifies the host collapses precedence into the sidecar.
    let cfg: ProjectConfig = toml::from_str(
        r#"
            [hosting]
            function_egress = ["api.stripe.com", "api.twilio.com"]
            [functions.narrow]
            source = "narrow"
            egress = ["api.stripe.com", "evil.com"]
            [functions.inherit]
            source = "inherit"
            [functions.boxed]
            source = "boxed"
            egress = false
            "#,
    )
    .unwrap();
    write_sidecars(&mut &*job, dir, &render_sidecars(&cfg).unwrap()).unwrap();

    let read = |n: &str| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(dir.join("_functions").join(n)).unwrap()).unwrap()
    };
    // evil.com intersected out of the ceiling.
    assert_eq!(
        read("narrow.json")["egress"]["allowlist"],
        serde_json::json!(["api.stripe.com"])
    );
    // Omitted → the project ceiling verbatim (NOT allow-all).
    let inherit = read("inherit.json");
    let mut got: Vec<String> = inherit["egress"]["allowlist"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec!["api.stripe.com".to_string(), "api.twilio.com".to_string()]
    );
    // `false` → sandbox (snake_case unit variant).
    assert_eq!(read("boxed.json")["egress"], serde_json::json!("sandbox"));
}

#[test]
fn a_guarded_site_link_refuses_underscore_toplevel() {
    // B-1: a tenant whose single-site root (`public = "."`) carries a planted
    // `_functions/<fn>.json` must NOT clobber the host-authored sidecar. The guarded link
    // refuses `_`-prefixed TOP-LEVEL entries but keeps ordinary content and nested
    // `_`-prefixed framework dirs.
    let job = JobDisk::for_test(&scratch_dir("jkb-guard"));
    let src = job.workspace().join("src");
    let dst = job.staged().join("site");
    std::fs::create_dir_all(src.join("_functions")).unwrap();
    std::fs::create_dir_all(src.join("sub/_next")).unwrap();
    std::fs::write(src.join("_functions/api.json"), "{\"egress\":\"default\"}").unwrap();
    std::fs::write(src.join("_routes.json"), "tenant").unwrap();
    std::fs::write(src.join("index.html"), "hi").unwrap();
    std::fs::write(src.join("sub/_next/app.js"), "ok").unwrap();

    ops::link_tree(&mut &*job, &src, &dst, true).unwrap();

    // Top-level `_`-prefixed tenant entries refused…
    assert!(
        !dst.join("_functions").exists(),
        "top-level _functions must be refused"
    );
    assert!(
        !dst.join("_routes.json").exists(),
        "top-level _routes.json must be refused"
    );
    // …ordinary content + NESTED `_`-prefixed dirs preserved.
    assert!(dst.join("index.html").exists());
    assert!(
        dst.join("sub/_next/app.js").exists(),
        "nested _next is fine (guard is top-level only)"
    );
}

/// The host re-applies `[project] ignore` on intake: a source tree that arrives
/// unfiltered (a git-push archive, an older CLI) must still never have an ignored path
/// served by a committed site. Static-only, so no build VM is involved.
#[tokio::test]
async fn intake_drops_ignored_paths_from_unfiltered_source() {
    use jkbase_control::store::Store;
    let data = scratch_dir("jkb-intake-ignore");
    let src = data.join("src");
    let put = |rel: &str, c: &str| {
        let p = src.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, c).unwrap();
    };
    put(
        "jkbase.toml",
        "[project]\nname = \"ig\"\nignore = [\"public/.env\", \"**/*.map\", \"public/drafts\"]\n[sites.docs]\npublic = \"./public\"\n",
    );
    put("public/index.html", "<h1>hi</h1>");
    put("public/.env", "SECRET=1");
    put("public/js/app.js.map", "{}");
    put("public/drafts/wip.html", "wip");
    let tarbuf = tar_gz(&src);

    let store = Store::open(&data.join("t.redb")).unwrap();
    save_building_record(&store, "ig", 1);
    let deps = host_only_deps(
        &data,
        store,
        BuildNetwork::Offline,
        crate::build_mem_budget::BuildMemBudget::unlimited(),
    );

    // A test job: held for the call, as the control API's deploy lock would be.
    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();

    let staged = run_project_build("ig".into(), 1, tarbuf, BuildOptions::default(), deps, lock)
        .await
        .unwrap();
    let site = staged.join("_site_docs");
    assert!(site.join("index.html").exists(), "kept content is served");
    assert!(
        !site.join(".env").exists(),
        "ignored file must not be served"
    );
    assert!(
        !site.join("js/app.js.map").exists(),
        "ignored glob must not be served"
    );
    assert!(
        !site.join("drafts").exists(),
        "ignored dir must not be served"
    );

    let _ = std::fs::remove_dir_all(&data);
}
