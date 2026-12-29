//! The Dockerfile layer cache (design §6) on a real build VM: a target's container store
//! persists across deploys, captured at the seal, and the next build of the target starts from
//! it. This is the "a rebuild reuses layers" half of the long-builds card's done-when.

use super::df_harness::{
    DfOptions, assert_newest_build_all_cache_hits, cached_images, dockerfile_build, fresh_project,
    layer_cache_image, py_server, target_reused, write_df_project,
};
use super::*;

/// buildah's tag for the image a single-phase build produces (jkbuild's `jkbuild-app:latest`).
const APP_IMAGE: &str = "localhost/jkbuild-app:latest";

/// A single-phase Dockerfile with a real fetch step (`apk add` through the proxy) and a slow
/// one (a 60 s `RUN sleep`, standing in for a slow compile), so a warm cache shows in the time.
const WARM_DOCKERFILE: &str = "FROM python:3.12-alpine\nRUN apk add --no-cache curl\n\
                               RUN sleep 60 && echo warmed > /warmed\n\
                               COPY server.py /server.py\nCMD [\"python3\", \"/server.py\"]\n";

/// A second deploy with nothing changed (`--rebuild`, so it builds in a VM instead of reusing
/// the target's artifact) takes every layer from the persistent layer cache: each step image it
/// reports is one the first build made, the final image is the same, and it is faster by at
/// least the slow step. It then serves HTTP 200.
#[tokio::test]
#[ignore = "dockerfile layer cache: KVM + root + dockerfile.ext4 + baselayers + agent + internet + `sudo tools/dev net`"]
async fn dockerfile_rebuild_reuses_the_layer_cache() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let (project, redb) = ("dfwarm", "onbox-dfwarm.redb");
    fresh_project(&data, project, redb);
    let src = data.join("dfwarm-src");
    let server = py_server("warm");
    write_df_project(&src, None, 8080, WARM_DOCKERFILE, &[("server.py", &server)]);

    let Some(first) = dockerfile_build(project, redb, &src, 1, DfOptions::default()).await else {
        return;
    };
    let first_wall = first.wall;
    let fx = first.ok("cold single-phase build");
    let _ = std::fs::remove_dir_all(&fx.staged);
    drop(fx);
    let cache = layer_cache_image(&data, project);
    let app_image = cached_images(&cache)
        .remove(APP_IMAGE)
        .expect("build 1's seal captured the built image");

    let rebuild = DfOptions {
        rebuild: true,
        ..DfOptions::default()
    };
    let second = dockerfile_build(project, redb, &src, 2, rebuild)
        .await
        .expect("the box ran build 1");
    let second_wall = second.wall;
    let fx = second.ok("warm single-phase rebuild");
    assert!(!target_reused(&fx, project, 2), "--rebuild builds in a VM");

    let steps = assert_newest_build_all_cache_hits(&cache, "the unchanged rebuild");
    assert!(
        steps >= 3,
        "the build reported its RUN and COPY steps: {steps}"
    );
    assert_eq!(
        cached_images(&cache).get(APP_IMAGE),
        Some(&app_image),
        "the rebuild produced build 1's image"
    );
    assert!(
        second_wall + Duration::from_secs(45) < first_wall,
        "a warm rebuild skips the 60 s step: cold {first_wall:?}, warm {second_wall:?}"
    );

    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "dfwarm",
        "172.27.4.1",
        "172.27.4.2",
        "AA:FC:00:00:27:42",
    )
    .await
    .expect("the image rebuilt from the layer cache should serve HTTP 200");
    assert_eq!(body, "warm");
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: unchanged rebuild took all {steps} step images from the layer cache (image \
         {app_image}); cold {first_wall:?} -> warm {second_wall:?}"
    );
}
