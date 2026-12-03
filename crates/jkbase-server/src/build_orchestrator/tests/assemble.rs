//! Non-build artifacts: sidecars, site content copies, and `[project] ignore` on intake.

use super::*;

#[test]
fn sidecars_written_only_when_present() {
    let dir = std::env::temp_dir().join(format!("jkb-asm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg: ProjectConfig =
        toml::from_str("[routes.\"a.example.com\"]\nservice = \"function\"\nname = \"api\"\n")
            .unwrap();
    assemble_sidecars(&cfg, &dir).unwrap();
    assert!(dir.join("_routes.json").exists());
    assert!(!dir.join("_sites.json").exists());
    assert!(!dir.join("_schedules.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn assemble_sidecars_stamps_resolved_function_egress() {
    let dir = std::env::temp_dir().join(format!("jkb-fnegress-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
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
    assemble_sidecars(&cfg, &dir).unwrap();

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
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn copy_filtered_guarded_refuses_underscore_toplevel() {
    // B-1: a tenant whose single-site root (`public = "."`) carries a planted
    // `_functions/<fn>.json` must NOT clobber the host-authored sidecar. The guarded copy
    // refuses `_`-prefixed TOP-LEVEL entries but keeps ordinary content and nested
    // `_`-prefixed framework dirs.
    let base = std::env::temp_dir().join(format!("jkb-guard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let src = base.join("src");
    let dst = base.join("dst");
    std::fs::create_dir_all(src.join("_functions")).unwrap();
    std::fs::create_dir_all(src.join("sub/_next")).unwrap();
    std::fs::write(src.join("_functions/api.json"), "{\"egress\":\"default\"}").unwrap();
    std::fs::write(src.join("_routes.json"), "tenant").unwrap();
    std::fs::write(src.join("index.html"), "hi").unwrap();
    std::fs::write(src.join("sub/_next/app.js"), "ok").unwrap();

    copy_filtered_guarded(&src, &dst).unwrap();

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
    let _ = std::fs::remove_dir_all(&base);
}

/// The host re-applies `[project] ignore` on intake: a source tree that arrives
/// unfiltered (a git-push archive, an older CLI) must still never have an ignored path
/// served by a committed site. Static-only, so no build VM is involved.
#[tokio::test]
async fn intake_drops_ignored_paths_from_unfiltered_source() {
    use jkbase_control::store::{BuildPhase, BuildRecord, Store};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let data = std::env::temp_dir().join(format!("jkb-intake-ignore-{nanos}"));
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

    let mut tarbuf = Vec::new();
    {
        let enc = flate2::write::GzEncoder::new(&mut tarbuf, flate2::Compression::fast());
        let mut tb = tar::Builder::new(enc);
        tb.append_dir_all(".", &src).unwrap();
        tb.into_inner().unwrap().finish().unwrap();
    }

    let store = Store::open(&data.join("t.redb")).unwrap();
    store
        .save_build(&BuildRecord {
            project_id: "ig".into(),
            build_id: 1,
            phase: BuildPhase::Building,
            targets: vec![],
            log_tail: String::new(),
            phase_timings_ms: Default::default(),
            deployed_version: None,
            error: None,
            source_commit: None,
            created_at: now(),
            updated_at: now(),
        })
        .unwrap();
    let deps = Arc::new(BuildDeps {
        jailer_bin: PathBuf::new(),
        firecracker_bin: PathBuf::new(),
        kernel_path: PathBuf::new(),
        data_dir: data.clone(),
        deploy_dir: data.join("hosting"),
        toolchain_dir: data.join("toolchains"),
        store,
        chroot_base: data.join("bj"),
        cgroup_mount: PathBuf::new(),
        parent_cgroup: String::new(),
        uid: 0,
        gid: 0,
        timeout: Duration::from_secs(1),
        vcpu_count: 1,
        mem_size_mib: 128,
        cgroup_pids_max: 1,
        cgroup_mem_max_bytes: 1,
        cgroup_cpu_max: String::new(),
        scratch_size_bytes: 0,
        output_size_bytes: 0,
        console_log_max_bytes: 0,
        max_concurrent: 1,
        mem_budget: Arc::new(crate::build_mem_budget::BuildMemBudget::unlimited()),
        net: None,
        fetch_deadline: Duration::from_secs(1),
        cache_locks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        cache_size_bytes: 0,
        agent_bin: None,
    });

    // A test job: held for the call, as the control API's deploy lock would be.

    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();

    let staged = run_project_build("ig".into(), 1, tarbuf, false, deps, lock).await.unwrap();
    let site = staged.join("_site_docs");
    assert!(site.join("index.html").exists(), "kept content is served");
    assert!(!site.join(".env").exists(), "ignored file must not be served");
    assert!(!site.join("js/app.js.map").exists(), "ignored glob must not be served");
    assert!(!site.join("drafts").exists(), "ignored dir must not be served");

    let _ = std::fs::remove_dir_all(&data);
}
