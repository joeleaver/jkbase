//! Bun apps: layered runtime, networked monorepo pruning, and a Solid/Vite build.

use super::*;

/// F — the WS4 acceptance demo: the **full pipeline** end to end. A real Bun
/// server is built through `run_project_build` (→ a layered app erofs blob),
/// the host resolves the layer plan + bakes the metadata image
/// (`compute_layer_plan` + `build_metadata_image`), and the **real
/// `jkbase-agent` runtime VM** boots with the metadata image + base/runtime/app
/// erofs layers → the agent composes the per-server overlay + pivot_root → bun
/// serves → HTTP 200. This is the first proof that the BUILT app layer (not a
/// hand-rolled one) composes with the shared store layers and serves through the
/// production runtime path.
///
///   cargo test -p jkbase-server --no-run
///   sudo env JKB_DATA=/abs/jkbob JKB_FC_RELEASE=/abs/.firecracker/release-v1.15.1-x86_64 \
///       JKB_BASELAYERS=/abs/.firecracker/baselayers \
///       JKB_AGENT=/abs/target/x86_64-unknown-linux-musl/release/jkbase-agent \
///       <test-bin> --ignored --nocapture bun_layered_pipeline_to_http_200
///
/// Needs everything `bun_server_build_through_orchestrator` needs, plus the
/// populated baselayers store (`JKB_BASELAYERS`, default `$JKB_DATA/baselayers`)
/// and the musl agent binary (`JKB_AGENT`). Uses a point-to-point tap
/// (172.31.0.1/24), sidestepping the dev-box jkbr0 bridge quirk.
#[tokio::test]
#[ignore = "full pipeline: needs KVM + root + bun.ext4 + baselayers + musl agent"]
async fn bun_layered_pipeline_to_http_200() {
    let Some(fx) = bun_pipeline_build("bunpipe", 1, Workload::OfflineNoDep).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "pipe",
        "172.30.0.1",
        "172.30.0.2",
        "AA:FC:00:00:30:02",
    )
    .await
    .expect("agent should proxy HTTP 200 from the layered bun server");
    assert_eq!(body, "ok");
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: build -> layered collection -> metadata image -> real agent runtime -> HTTP 200 ({body:?})"
    );
}

/// Networked — the real-dependency proof. A Bun server importing `ms` is built
/// through `run_project_build` with the isolated build network + egress proxy, so
/// `bun install` MUST fetch `ms` through the proxy (fetch-then-seal), then the
/// layered runtime serves a response computed with `ms` → HTTP 200 "ok 1m". The
/// 200 proves the dependency was fetched through the proxy AND the app runs with
/// it. This is the gate before any non-trivial app can be deployed.
///
///   cargo test -p jkbase-server --no-run
///   sudo tools/setup-build-net.sh   # once: provision jkbuild0 + the firewall
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture bun_networked_pipeline_to_http_200
///
/// Needs everything `bun_layered_pipeline_to_http_200` needs, PLUS outbound
/// internet and the provisioned build bridge (`sudo tools/setup-build-net.sh`).
#[tokio::test]
#[ignore = "networked pipeline: + internet + provisioned build bridge (setup-build-net.sh)"]
async fn bun_networked_pipeline_to_http_200() {
    let Some(fx) = bun_pipeline_build("bunnet", 1, Workload::NetworkedMonorepo).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };

    // Lean-layer proof: the built app erofs carries the PRODUCTION deps (ms, debug)
    // but NOT the dev dep (typescript) — pruned out of the runtime layer.
    assert_app_layer_pruned(&fx.staged).await;

    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "netpipe",
        "172.28.0.1",
        "172.28.0.2",
        "AA:FC:00:00:28:02",
    )
    .await
    .expect("agent should serve 200 using the proxy-fetched `ms` dependency");
    assert_eq!(
        body, "ok 1m",
        "response uses ms(60000)=1m — proves `ms` was fetched through the egress proxy and runs"
    );
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: networked bun install (ms+debug via proxy, sealed) + lean prune (no typescript) -> layered runtime -> HTTP 200 ({body:?})"
    );
}

/// Mount the staged app erofs layer and assert the lean prune kept production deps
/// (ms, debug) and dropped the dev dep (typescript).
async fn assert_app_layer_pruned(staged: &Path) {
    let layers_dir = staged.join("_layers");
    let app_erofs = std::fs::read_dir(&layers_dir)
        .expect("_layers dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "erofs"))
        .expect("app erofs layer present");
    let mnt = staged.join("_probe-mnt");
    let _ = std::fs::create_dir_all(&mnt);
    sh(
        "mount",
        &[
            "-t",
            "erofs",
            "-o",
            "ro,loop",
            app_erofs.to_str().unwrap(),
            mnt.to_str().unwrap(),
        ],
    )
    .await
    .expect("mount app erofs");
    let nm = mnt.join("app/node_modules");
    let present = |p: &str| nm.join(p).exists();
    let (has_ms, has_debug, has_ts) = (present("ms"), present("debug"), present("typescript"));
    let _ = sh("umount", &[mnt.to_str().unwrap()]).await;
    let _ = std::fs::remove_dir_all(&mnt);
    assert!(has_ms, "production dep `ms` must be in the app layer");
    assert!(has_debug, "production dep `debug` must be in the app layer");
    assert!(
        !has_ts,
        "dev dep `typescript` must be PRUNED from the app layer"
    );
}

/// Networked Solid/Vite regression guard. A minimal Solid SPA is built through
/// `run_project_build`; its `bun run build` (`vite build`) loads `vite-plugin-solid`,
/// which statically imports `solid-refresh/babel`. Under the BUN runtime that
/// resolves to `Cannot find module '../dist/babel.cjs' from ''` (a bun resolver
/// bug) — but `bun run build` delegates vite's `#!/usr/bin/env node` bin to real
/// node when the toolchain (`bun.ext4`) ships it, so the build completes fully
/// offline (post-seal). Without `node` in the toolchain this build FAILS — this is
/// the guard against regressing the `nodejs` apk in build-bun.apko.yaml.
///
///   cargo test -p jkbase-server --no-run
///   sudo tools/setup-build-net.sh   # once: provision jkbuild0 + the firewall
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… \
///       <test-bin> --ignored --nocapture bun_networked_solid_vite_build
///
/// Needs KVM + root + outbound internet + the provisioned build bridge. Build half
/// only — no runtime boot, so baselayers/agent are not required.
#[tokio::test]
#[ignore = "networked: + internet + provisioned build bridge (setup-build-net.sh); regression guard — needs `node` in bun.ext4"]
async fn bun_networked_solid_vite_build() {
    let Some(fx) = bun_pipeline_build("bunsolid", 1, Workload::NetworkedSolidVite).await else {
        return;
    };
    // `run_project_build` returning Ok already means `vite build` ran to completion
    // (a failed build bails the compile phase); this asserts the bundle physically
    // landed in the app layer.
    assert_app_layer_has_dist(&fx.staged).await;
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: networked Solid/Vite `bun run build` delegated to node -> dist/ in the app layer"
    );
}

/// Mount the staged app erofs layer and assert the Vite build output landed at
/// `app/dist/index.html` (proves `bun run build` produced a bundle, not just exit 0).
async fn assert_app_layer_has_dist(staged: &Path) {
    let layers_dir = staged.join("_layers");
    let app_erofs = std::fs::read_dir(&layers_dir)
        .expect("_layers dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "erofs"))
        .expect("app erofs layer present");
    let mnt = staged.join("_probe-dist-mnt");
    let _ = std::fs::create_dir_all(&mnt);
    sh(
        "mount",
        &[
            "-t",
            "erofs",
            "-o",
            "ro,loop",
            app_erofs.to_str().unwrap(),
            mnt.to_str().unwrap(),
        ],
    )
    .await
    .expect("mount app erofs");
    let has_dist = mnt.join("app/dist/index.html").exists();
    let _ = sh("umount", &[mnt.to_str().unwrap()]).await;
    let _ = std::fs::remove_dir_all(&mnt);
    assert!(
        has_dist,
        "vite build output app/dist/index.html must be in the app layer (proves `bun run build` ran under node)"
    );
}
