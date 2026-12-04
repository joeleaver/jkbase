//! The orchestrator control plane end to end: fan-out, per-target reuse, and
//! monorepo build contexts.

use super::*;

#[tokio::test]
#[ignore = "needs KVM + root + baked toolchain; set JKB_DATA + JKB_FC_RELEASE"]
async fn full_fanout_builds_all_targets() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let Ok(fc_release) = std::env::var("JKB_FC_RELEASE").map(PathBuf::from) else {
        eprintln!("skip: set JKB_FC_RELEASE");
        return;
    };

    // Fixture source: 2 functions (one scheduled) + 1 server + a named site.
    let src = data.join("fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    write(
        src.join("jkbase.toml"),
        r#"
[project]
name = "fixture"
[functions.api]
source = "./functions/api"
[functions.cron]
source = "./functions/cron"
schedule = "*/5 * * * *"
[servers.web]
source = "./server"
port = 8080
[servers.web.health_check]
path = "/healthz"
[sites.docs]
public = "./public"
"#,
    );
    write(src.join("functions/api/build.sh"), FN_BUILD);
    write(src.join("functions/cron/build.sh"), FN_BUILD);
    // A real (offline, no-dep) Bun server: a server build must produce a LAYERED export
    // (`/layers/index.json` + app erofs), which only a real buildpack toolchain makes — the
    // old flat-tarball `build.sh` contract is gone.
    write(
        src.join("server/server.ts"),
        "Bun.serve({ port: Number(process.env.PORT) || 8080, fetch() { return new Response(\"ok\\n\"); } });\n",
    );
    write(
        src.join("server/package.json"),
        "{\n  \"name\": \"fanweb\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
    );
    write(src.join("public/index.html"), "<h1>docs</h1>");

    let mut tarbuf = Vec::new();
    {
        let enc = flate2::write::GzEncoder::new(&mut tarbuf, flate2::Compression::fast());
        let mut tb = tar::Builder::new(enc);
        tb.append_dir_all(".", &src).unwrap();
        tb.into_inner().unwrap().finish().unwrap();
    }

    // This test is about the control plane (fan-out, assembly, per-target records), so it
    // pins the toolchain set: the busybox passthrough `default.ext4` (runs the functions'
    // `build.sh`) and `bun.ext4` (the server). Pointing at the box's real toolchain dir would
    // select `jkbuild-function.ext4` for the functions once it is baked, and the real function
    // builder (correctly) rejects a source with no Cargo.toml / package.json: "no function
    // builder matched the source".
    let toolchains = data.join("fanout-toolchains");
    let _ = std::fs::remove_dir_all(&toolchains);
    std::fs::create_dir_all(&toolchains).unwrap();
    for image in ["default.ext4", "bun.ext4"] {
        let from = data.join("toolchains").join(image);
        if !from.exists() {
            eprintln!("skip: no {image} toolchain at {}", from.display());
            return;
        }
        let to = toolchains.join(image);
        std::fs::hard_link(&from, &to)
            .or_else(|_| std::fs::copy(&from, &to).map(drop))
            .unwrap();
    }

    let store = Store::open(&data.join("onbox-test.redb")).unwrap();
    let (project_id, build_id) = ("fixture", 1u64);
    register_project(&store, project_id);
    store
        .save_build(&BuildRecord {
            project_id: project_id.into(),
            build_id,
            phase: BuildPhase::Building,
            targets: vec![],
            log_tail: String::new(),
            phase_timings_ms: Default::default(),
            deployed_version: None,
            error: None,
            source_commit: None,
            build_timeout_secs: None,
            notes: Vec::new(),
            created_at: now(),
            updated_at: now(),
        })
        .unwrap();

    let deps = Arc::new(BuildDeps {
        jailer_bin: fc_release.join("jailer-v1.15.1-x86_64"),
        firecracker_bin: fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: data.join("vmlinux.bin"),
        data_dir: data.clone(),
        deploy_dir: data.join("hosting"),
        toolchain_dir: toolchains.clone(),
        store: store.clone(),
        chroot_base: data.join("bj"),
        cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
        parent_cgroup: "jkbase-build".into(),
        uid: 100_000,
        gid: 100_000,
        timeout: Duration::from_secs(120),
        vcpu_count: 1,
        mem_size_mib: 1024,
        cgroup_pids_max: 512,
        cgroup_mem_max_bytes: 1536 * 1024 * 1024,
        cgroup_cpu_max: "100000 100000".into(),
        scratch_size_bytes: 256 * 1024 * 1024,
        output_size_bytes: 64 * 1024 * 1024,
        console_log_max_bytes: 1024 * 1024,
        max_concurrent: 2,
        mem_budget: Arc::new(crate::build_mem_budget::BuildMemBudget::unlimited()),
        disk_budget: Arc::new(crate::build_disk_budget::BuildDiskBudget::unlimited()),
        net: crate::build_orchestrator::BuildNetwork::Offline,
        fetch_deadline: Duration::from_secs(60),
        cache_locks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        cache_size_bytes: 512 * 1024 * 1024,
        agent_bin: None,
    });
    std::fs::create_dir_all(&deps.chroot_base).unwrap();

    // A test job: held for the call, as the control API's deploy lock would be.

    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();

    let staged = run_project_build(project_id.into(), build_id, tarbuf, BuildOptions::default(), deps.clone(), lock)
        .await
        .expect("fan-out build should succeed");

    // Per-target artifacts assembled into the deploy shape.
    assert!(staged.join("_functions/api.wasm").exists(), "api.wasm");
    assert!(staged.join("_functions/cron.wasm").exists(), "cron.wasm");

    // Server manifest = build-derived cmd/env/working_dir + jkbase.toml port/health, plus the
    // app layer it stacks on the shared runtime.
    let mani: serde_json::Value =
        serde_json::from_slice(&std::fs::read(staged.join("_servers/web.json")).unwrap())
            .unwrap();
    assert_eq!(mani["port"], 8080);
    assert_eq!(mani["cmd"][0], "/opt/bun/bin/bun");
    assert_eq!(mani["working_dir"], "/app");
    assert_eq!(mani["runtime"], "bun");
    assert_eq!(mani["health_check"]["path"], "/healthz");
    let app_layer = mani["app_layer"].as_str().expect("app_layer recorded");
    assert!(
        staged.join("_layers").join(app_layer).is_file(),
        "web app layer staged"
    );

    // Sidecars + site content.
    assert!(staged.join("_sites.json").exists(), "_sites.json");
    assert!(staged.join("_schedules.json").exists(), "_schedules.json");
    assert!(
        staged.join("_site_docs/index.html").exists(),
        "site content"
    );

    // Per-target progress recorded for GET /builds/{id}.
    let rec = store.get_build(project_id, build_id).unwrap().unwrap();
    assert_eq!(rec.targets.len(), 3);
    assert!(rec.targets.iter().all(|t| t.phase == BuildPhase::Succeeded));

    // Build minutes metered on exit (3 VMs, each ≥1 wall-clock second).
    let month_start = jkbase_control::store::month_start_epoch(now());
    let billed = store
        .sum_month_to_date(project_id, month_start)
        .unwrap()
        .build_seconds;
    assert!(billed >= 3, "expected ≥3 build-seconds, got {billed}");

    let _ = std::fs::remove_dir_all(&staged);
    println!("PASS: real run_project_build fan-out — 2 fn + 1 server + sidecars + manifest");
}

/// On-box: a real Bun server is built **through the orchestrator control
/// plane** — `run_project_build` resolves `language="bun"` →
/// `select_toolchain` picks `bun.ext4` → the `jkbuild` lifecycle runs
/// `bun install` in-VM → the flat `/rootfs.tar.gz` + `/manifest.json` are
/// collected into `staged/_servers/{name}.{tar.gz,json}` with the launch
/// contract intact (`cmd=[/opt/bun/bin/bun,run,start]`, `working_dir=/app`,
/// `NODE_ENV=production`). This proves the server-side wiring the
/// `bun_build_smoke` example exercises only at the build-VM layer. Offline
/// (no deps), so no egress proxy / seal.
///
///   cargo test -p jkbase-server --no-run
///   sudo env JKB_DATA=/abs/jkbob JKB_FC_RELEASE=/abs/.firecracker/release-v1.15.1-x86_64 \
///       <test-bin> --ignored --nocapture bun_server_build_through_orchestrator
///
/// Expects `$JKB_DATA/toolchains/bun.ext4`, a guest kernel at
/// `$JKB_DATA/vmlinux.bin` (the adopted symlink; see `fixture_kernel`), all on one filesystem,
/// and the parent build cgroup provisioned. Skips cleanly if `bun.ext4` is
/// absent (toolchain not baked).
#[tokio::test]
#[ignore = "needs KVM + root + baked bun.ext4; set JKB_DATA + JKB_FC_RELEASE"]
async fn bun_server_build_through_orchestrator() {
    let Some(fx) = bun_pipeline_build("bunfix", 1, Workload::OfflineNoDep).await else {
        return;
    };
    let staged = &fx.staged;
    let store = &fx.store;
    let (project_id, build_id) = ("bunfix", 1u64);

    // Layered server artifact assembled into the deploy shape: NO flat tarball;
    // instead a content-addressed app erofs blob under _layers/.
    assert!(
        !staged.join("_servers/api.tar.gz").exists(),
        "no flat tarball in layered mode"
    );

    // Manifest = jkbuild launch contract + jkbase.toml port + the layer refs the
    // host deploy path needs (app_layer filename + runtime language).
    let mani: serde_json::Value =
        serde_json::from_slice(&std::fs::read(staged.join("_servers/api.json")).unwrap())
            .unwrap();
    assert_eq!(mani["port"], 3000);
    assert_eq!(
        mani["cmd"],
        serde_json::json!(["/opt/bun/bin/bun", "run", "start"]),
        "absolute Bun launch command"
    );
    assert_eq!(mani["working_dir"], "/app");
    assert_eq!(mani["env"]["NODE_ENV"], "production");
    assert_eq!(
        mani["runtime"], "bun",
        "runtime language recorded for host injection"
    );
    let app_layer = mani["app_layer"].as_str().expect("app_layer recorded");
    assert!(
        app_layer.starts_with("sha256-") && app_layer.ends_with(".erofs"),
        "app_layer is a content-addressed erofs blob name: {app_layer}"
    );
    // The dumped + sha256-verified app blob is staged under _layers/.
    assert!(
        staged.join("_layers").join(app_layer).exists(),
        "app erofs blob staged"
    );
    assert_eq!(
        mani["app_digest"]
            .as_str()
            .map(|d| d.replace("sha256:", "sha256-") + ".erofs")
            .as_deref(),
        Some(app_layer),
        "app_digest matches the blob filename"
    );

    // Per-target progress + billing recorded.
    let rec = store.get_build(project_id, build_id).unwrap().unwrap();
    assert_eq!(rec.targets.len(), 1);
    assert_eq!(rec.targets[0].phase, BuildPhase::Succeeded);
    let month_start = jkbase_control::store::month_start_epoch(now());
    let billed = store
        .sum_month_to_date(project_id, month_start)
        .unwrap()
        .build_seconds;
    assert!(billed >= 1, "expected ≥1 build-second, got {billed}");

    let _ = std::fs::remove_dir_all(staged);
    println!(
        "PASS: run_project_build drove bun.ext4 -> layered app erofs blob + launch manifest"
    );
}

/// E2E for per-target build reuse (`build_cache`) on the monorepo shape it exists for: a
/// `context = "."` server beside a committed static site. Five real builds over one data dir:
///   1. first build → the server builds in a VM (a miss) and is recorded;
///   2. edit ONLY the site + jkbase.toml (both `exclude`d from the server's input) → the
///      server is REUSED (no VM), with the identical app layer — and the reused deployment
///      boots and serves;
///   3. edit the server's source → a miss, a new layer;
///   4. no change but `rebuild` → a VM build anyway;
///   5. no change → reused again (from build 4's record).
///
///   same env as `monorepo_context_resolves_sibling_path_dep` (bun.ext4 instead of rust.ext4)
#[tokio::test]
#[ignore = "build reuse e2e: KVM + root + bun.ext4 + build bridge + baselayers + agent"]
async fn per_target_build_reuse_skips_unchanged_server() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let src = data.join("reuse-fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(data.join("buildcache").join("reuse"));
    let _ = std::fs::remove_file(data.join("onbox-reuse.redb"));
    let manifest_with = |comment: &str, exclude: &str| {
        format!(
            "# {comment}\n[project]\nname = \"reusefix\"\n\n[sites.site]\npublic = \"site\"\nprefix = \"/site\"\n\n[servers.api]\nsource = \"server\"\ncontext = \".\"\n{exclude}language = \"bun\"\nport = 3000\ncommand = [\"/opt/bun/bin/bun\", \"run\", \"/app/server/server.ts\"]\n\n[routes.\"/\"]\nservice = \"server\"\nname = \"api\"\n"
        )
    };
    let manifest = |comment: &str| manifest_with(comment, "exclude = [\"site\", \"jkbase.toml\"]\n");
    let server = |body: &str| {
        format!("Bun.serve({{ port: Number(process.env.PORT) || 3000, fetch() {{ return new Response(\"{body}\"); }} }});\n")
    };
    write(src.join("jkbase.toml"), &manifest("v1"));
    write(src.join("site/index.html"), "<h1>one</h1>");
    // `context = "."` makes the root the bun workspace root (the buildpack installs there).
    write(
        src.join("package.json"),
        "{\n  \"name\": \"reuse-root\",\n  \"private\": true,\n  \"workspaces\": [\"server\"]\n}\n",
    );
    write(src.join("server/server.ts"), &server("v1"));
    write(
        src.join("server/package.json"),
        "{\n  \"name\": \"reusefix\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
    );
    let tuning = || BuildTuning {
        vcpu: 2,
        guest_mem_mib: 1024,
        cgroup_mem_mib: 1536,
        cgroup_cpu_max: "200000 100000",
        scratch_mib: 512,
        output_mib: 128,
        timeout_secs: 300,
        fetch_deadline_secs: 120,
    };
    // Build `id`, returning (api target cache_hit, api app layer file, staged dir, fixture).
    async fn build_noted(src: &Path, id: u64, rebuild: bool, tuning: BuildTuning) -> Option<(bool, String, Option<String>, BuildFixture)> {
        let fx = networked_lang_build_opts("reuse", "onbox-reuse.redb", "bun.ext4", src, tuning, id, rebuild)
            .await?
            .expect("build should succeed");
        let rec = fx.store.get_build("reuse", id).unwrap().unwrap();
        let api = rec.targets.iter().find(|t| t.name == "api").expect("api target recorded");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fx.staged.join("_servers/api.json")).unwrap()).unwrap();
        let layer = manifest["app_layer"].as_str().unwrap().to_string();
        assert!(fx.staged.join("_layers").join(&layer).is_file(), "build {id}: app layer staged");
        eprintln!("[reuse-e2e] build {id} rebuild={rebuild} cache_hit={} key={:?} layer={layer} note={:?}", api.cache_hit, api.cache_key, api.detail);
        Some((api.cache_hit, layer, api.detail.clone(), fx))
    }

    /// The common case: ignore the note.
    async fn build(src: &Path, id: u64, rebuild: bool, tuning: BuildTuning) -> Option<(bool, String, BuildFixture)> {
        build_noted(src, id, rebuild, tuning).await.map(|(hit, layer, _, fx)| (hit, layer, fx))
    }

    let Some((hit1, layer1, fx1)) = build(&src, 1, false, tuning()).await else { return };
    let _ = std::fs::remove_dir_all(&fx1.staged);
    drop(fx1);

    write(src.join("site/index.html"), "<h1>two</h1>");
    write(src.join("jkbase.toml"), &manifest("v2 — routes/comments change often"));
    let (hit2, layer2, fx2) = build(&src, 2, false, tuning()).await.unwrap();
    assert!(!hit1, "the first build is a VM build");
    assert!(hit2, "a site + manifest edit must not rebuild the context=\".\" server");
    assert_eq!(layer2, layer1, "the reused server ships the identical app layer");
    // The reused deployment is a real, bootable deployment.
    if let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx2) {
        let body = boot_layered_and_curl(&fx2, &store_dir, &agent_bin, "reuse", "172.21.0.1", "172.21.0.2", "AA:FC:00:00:21:02")
            .await
            .expect("the reused deployment should serve HTTP 200");
        assert_eq!(body, "v1");
    }
    let _ = std::fs::remove_dir_all(&fx2.staged);
    drop(fx2);

    write(src.join("server/server.ts"), &server("v2"));
    let (hit3, layer3, fx3) = build(&src, 3, false, tuning()).await.unwrap();
    assert!(!hit3, "a server source edit must rebuild");
    assert_ne!(layer3, layer1, "…producing a new app layer");
    let _ = std::fs::remove_dir_all(&fx3.staged);
    drop(fx3);

    let (hit4, layer4, fx4) = build(&src, 4, true, tuning()).await.unwrap();
    assert!(!hit4, "rebuild forces a VM build even with unchanged inputs");
    let _ = std::fs::remove_dir_all(&fx4.staged);
    drop(fx4);

    let (hit5, layer5, fx5) = build(&src, 5, false, tuning()).await.unwrap();
    assert!(hit5, "unchanged inputs reuse again");
    assert_eq!(layer5, layer4);
    let _ = std::fs::remove_dir_all(&fx5.staged);
    drop(fx5);

    // Discoverability: with NO `exclude`, the site is part of the server's input, so a
    // site-only edit rebuilds — and the build must tell the tenant exactly what to add.
    write(src.join("jkbase.toml"), &manifest_with("no exclude", ""));
    let (_, _, note6, fx6) = build_noted(&src, 6, false, tuning()).await.unwrap();
    assert!(note6.is_none(), "the manifest itself changed, so the advice can't claim otherwise: {note6:?}");
    let _ = std::fs::remove_dir_all(&fx6.staged);
    drop(fx6);
    write(src.join("site/index.html"), "<h1>three</h1>");
    let (hit7, _, note7, fx7) = build_noted(&src, 7, false, tuning()).await.unwrap();
    let _ = std::fs::remove_dir_all(&fx7.staged);
    assert!(!hit7, "without `exclude` the site is part of the server's input");
    let note7 = note7.expect("a rebuild caused only by hinted paths must advise excluding them");
    assert!(
        note7.contains("only from paths") && note7.contains("site") && note7.contains("[servers.api]"),
        "{note7}"
    );
    println!("PASS: per-target build reuse — excluded edits reuse the server (and it serves), source edits and --rebuild build, and an avoidable rebuild says how to avoid it:\n  {note7}");
}

/// Write a Rust WORKSPACE fixture into `src`: a virtual-workspace root, a `common`
/// library crate, and a `server` bin crate that path-depends on `../common` AND on
/// the registry crate `tiny_http`. The served HTTP body comes from the SIBLING
/// crate (`common::body()`), so a 200 proves `common` actually linked — not just
/// that the build ran. `with_context` picks the manifest: `true` adds
/// `context = "."` (mount the whole workspace → `../common` resolves); `false`
/// omits it (only `server/` is mounted → the sibling is absent → the build fails).
fn write_rust_monorepo(src: &Path, with_context: bool) {
    let _ = std::fs::remove_dir_all(src);
    write(
        src.join("Cargo.toml"),
        "[workspace]\nmembers = [\"common\", \"server\"]\nresolver = \"2\"\n",
    );
    write(
        src.join("common/Cargo.toml"),
        "[package]\nname = \"common\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        src.join("common/src/lib.rs"),
        "/// The HTTP body lives in the SIBLING crate — a 200 proves it linked.\npub fn body() -> &'static str {\n    \"ok\\n\"\n}\n",
    );
    write(
        src.join("server/Cargo.toml"),
        "[package]\nname = \"server\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncommon = { path = \"../common\" }\ntiny_http = \"0.12\"\n",
    );
    write(
        src.join("server/src/main.rs"),
        "fn main() {\n    let port: u16 = std::env::var(\"PORT\").ok().and_then(|p| p.parse().ok()).unwrap_or(3000);\n    let server = tiny_http::Server::http((\"0.0.0.0\", port)).unwrap();\n    println!(\"listening on {port}\");\n    for req in server.incoming_requests() {\n        // The body is the SIBLING crate's — proves `../common` resolved + linked.\n        let _ = req.respond(tiny_http::Response::from_string(common::body()));\n    }\n}\n",
    );
    // `context = "."` mounts the whole workspace at /src and builds in `server`;
    // omitting it mounts only `server/`, so `../common` points outside the mount.
    let context_line = if with_context {
        "context = \".\"\n"
    } else {
        ""
    };
    write(
        src.join("jkbase.toml"),
        &format!(
            "[project]\nname = \"monofix\"\n\n[servers.api]\nsource = \"server\"\n{context_line}language = \"rust\"\nport = 3000\n\n[routes.\"/\"]\nservice = \"server\"\nname = \"api\"\n"
        ),
    );
}

/// E2E for the monorepo build `context`: a Rust workspace whose `[servers.api]`
/// crate path-depends on an in-repo SIBLING crate. With `context = "."` the whole
/// workspace is mounted at `/src`, the build runs in `build_subdir = "server"`, the
/// `../common` path-dep RESOLVES, and the layered runtime serves the sibling's
/// bytes → HTTP 200. This is the exact case that FAILS today (only `server/` is
/// mounted) — see `monorepo_without_context_fails` for the negative control.
///
///   cargo test -p jkbase-server --no-run
///   sudo tools/setup-build-net.sh   # once
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture monorepo_context_resolves_sibling_path_dep
#[tokio::test]
#[ignore = "monorepo context e2e: KVM + root + rust.ext4 + rust runtime layer + agent + build bridge"]
async fn monorepo_context_resolves_sibling_path_dep() {
    let data = match std::env::var("JKB_DATA") {
        Ok(d) => PathBuf::from(d),
        Err(_) => {
            eprintln!("skip: set JKB_DATA");
            return;
        }
    };
    let src = data.join("monorepo-fixture-src");
    write_rust_monorepo(&src, /* with_context */ true);
    let Some(fx) = networked_lang_build(
        "mono",
        "onbox-mono.redb",
        "rust.ext4",
        &src,
        BuildTuning {
            vcpu: 4,
            guest_mem_mib: 2048,
            cgroup_mem_mib: 2560,
            cgroup_cpu_max: "400000 100000",
            // cargo release build of tiny_http + deps writes a big target/ dir.
            scratch_mib: 2048,
            output_mib: 128,
            timeout_secs: 600,
            fetch_deadline_secs: 240,
        },
        1,
    )
    .await
    else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "monop",
        "172.25.0.1",
        "172.25.0.2",
        "AA:FC:00:00:25:02",
    )
    .await
    .expect("agent should serve HTTP 200 from the monorepo server (sibling path-dep linked)");
    assert_eq!(
        body, "ok",
        "the served body is the SIBLING crate's `common::body()`"
    );
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: monorepo `context = \".\"` -> ../common resolves -> layered rust runtime -> HTTP 200 ({body:?})"
    );
}

/// Negative control proving the feature is load-bearing: the SAME workspace fixture
/// WITHOUT `context` mounts only `server/`, so `../common` is absent and the build
/// MUST fail (cargo can't load the path-dep). If this ever passes, the positive test
/// above proves nothing.
#[tokio::test]
#[ignore = "monorepo context e2e (negative): KVM + root + rust.ext4 + build bridge"]
async fn monorepo_without_context_fails() {
    let data = match std::env::var("JKB_DATA") {
        Ok(d) => PathBuf::from(d),
        Err(_) => {
            eprintln!("skip: set JKB_DATA");
            return;
        }
    };
    let src = data.join("monorepo-fixture-src-nocontext");
    write_rust_monorepo(&src, /* with_context */ false);
    let Some(res) = networked_lang_build_try(
        "moneg",
        "onbox-moneg.redb",
        "rust.ext4",
        &src,
        BuildTuning {
            vcpu: 4,
            guest_mem_mib: 2048,
            cgroup_mem_mib: 2560,
            cgroup_cpu_max: "400000 100000",
            scratch_mib: 2048,
            output_mib: 128,
            timeout_secs: 600,
            fetch_deadline_secs: 240,
        },
        1,
    )
    .await
    else {
        return;
    };
    let err = match res {
        Ok(_) => panic!(
            "build WITHOUT `context` unexpectedly SUCCEEDED — only server/ is mounted, so the \
             `../common` sibling path-dep should be absent and cargo should fail"
        ),
        Err(e) => format!("{e:#}"),
    };
    // Must fail INSIDE the build (the buildpack/cargo can't load the path-dep), not
    // earlier on some unrelated host-side failure (e.g. reaching the Firecracker API
    // socket) — otherwise this control proves nothing about the `context` feature.
    let lc = err.to_lowercase();
    assert!(
        err.contains("api:") && !lc.contains("socket") && !lc.contains("sun_len"),
        "expected an in-VM build failure for the missing `../common` sibling, got: {err}"
    );
    println!(
        "PASS (negative): no `context` -> ../common absent -> build fails as expected\n  error: {err}"
    );
}
