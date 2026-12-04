//! `builder = "dockerfile"` built and served as a self-contained image layer, single-phase.

use super::df_harness::{
    DfOptions, REMOTE_ADD_URL, dockerfile_build, fresh_project, py_server, remote_add_dockerfile,
    write_df_project,
};
use super::*;

/// Build a user Dockerfile SERVER-SIDE through `run_project_build` with the
/// dockerfile toolchain + the isolated build net. The Dockerfile's `FROM`
/// pulls through the 3129 PUBLIC-ANY proxy (Docker Hub is NOT on the
/// allowlist), its `RUN` exercises crun, and buildah flattens the image into
/// ONE self-contained `image/self` erofs layer. Returns the staged deployment.
async fn dockerfile_pipeline_build(project_id: &str, build_id: u64) -> Option<BuildFixture> {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return None;
    };
    // Fixture: ONE server built from a user Dockerfile. The image serves "ok" on
    // $PORT (the platform routing contract). builder="dockerfile" → image/self.
    let src = data.join(format!("df-fixture-src-{project_id}"));
    let _ = std::fs::remove_dir_all(&src);
    write(
        src.join("jkbase.toml"),
        "[project]\nname = \"dffix\"\n[servers.api]\nbuilder = \"dockerfile\"\ndockerfile = \"./svc/Dockerfile\"\nport = 8080\n[routes.\"/\"]\nservice = \"server\"\nname = \"api\"\n",
    );
    // FROM (pull via 3129) + RUN (crun) + COPY + a relative CMD (resolved via the
    // image's own PATH — exercises the image/self non-clobbering env path).
    write(
        src.join("svc/Dockerfile"),
        "FROM python:3.12-alpine\nRUN echo built-in-vm > /built.txt\nCOPY server.py /server.py\nCMD [\"python3\", \"/server.py\"]\n",
    );
    write(src.join("svc/server.py"), &py_server("ok"));
    let build = dockerfile_build(
        project_id,
        "onbox-df.redb",
        &src,
        build_id,
        DfOptions::default(),
    )
    .await?;
    Some(build.ok("dockerfile server build"))
}

/// Assert the dockerfile build produced exactly ONE app erofs layer and the
/// server manifest is marked image/self (single-layer runtime, no base/runtime).
async fn assert_image_self_single_layer(staged: &Path) {
    let layers: Vec<_> = std::fs::read_dir(staged.join("_layers"))
        .expect("_layers dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "erofs"))
        .collect();
    assert_eq!(
        layers.len(),
        1,
        "a dockerfile build is ONE self-contained app layer"
    );
    let mani: serde_json::Value =
        serde_json::from_slice(&std::fs::read(staged.join("_servers/api.json")).unwrap()).unwrap();
    assert_eq!(
        mani["runtime"], "image/self",
        "dockerfile server runtime must be image/self"
    );
}

/// The dockerfile-builder acceptance proof: a user Dockerfile is built
/// server-side (buildah `FROM` via the 3129 public-any proxy + a `RUN` via crun),
/// flattened into ONE image/self erofs layer, and the layered runtime boots it as
/// a single lowerdir (the image's own python entrypoint, resolved via the image's
/// PATH) → HTTP 200. End-to-end proof of `builder = "dockerfile"` on B2.
///
///   cargo test -p jkbase-server --no-run
///   sudo tools/dev net   # jkbuild0 + firewall (3128+3129) + cgroup
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture dockerfile_pipeline_to_http_200
///
/// Needs KVM + root + dockerfile.ext4 + baselayers + the musl agent + outbound
/// internet + the provisioned build bridge (`sudo tools/dev net`).
#[tokio::test]
#[ignore = "dockerfile pipeline: KVM + root + dockerfile.ext4 + baselayers + agent + internet + `sudo tools/dev net`"]
async fn dockerfile_pipeline_to_http_200() {
    let Some(fx) = dockerfile_pipeline_build("dfpipe", 1).await else {
        return;
    };
    assert_image_self_single_layer(&fx.staged).await;
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "dfpipe",
        "172.27.0.1",
        "172.27.0.2",
        "AA:FC:00:00:27:02",
    )
    .await
    .expect("agent should serve HTTP 200 from the dockerfile-built image/self server");
    assert_eq!(
        body, "ok",
        "the image's own python entrypoint serves 'ok' on $PORT"
    );
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: builder=dockerfile (buildah FROM via 3129 public-any + RUN via crun) -> single image/self erofs layer -> runtime -> HTTP 200 ({body:?})"
    );
}

/// Design §4.6: a remote `ADD` is refused only in two-phase mode. A single-phase build (no
/// `fetch_stage`) runs wholly online, so `ADD https://…` downloads through the 3129 public-any
/// proxy, as it always has, and the image serves the downloaded file. The same Dockerfile with
/// `fetch_stage` set is refused (`two_phase::remote_add_is_refused_in_two_phase_mode`).
#[tokio::test]
#[ignore = "dockerfile pipeline: KVM + root + dockerfile.ext4 + baselayers + agent + internet + `sudo tools/dev net`"]
async fn dockerfile_single_phase_remote_add_builds() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    fresh_project(&data, "dfadd", "onbox-dfadd.redb");
    let src = data.join("dfadd-src");
    write_df_project(&src, None, 8080, &remote_add_dockerfile(), &[]);
    let Some(build) =
        dockerfile_build("dfadd", "onbox-dfadd.redb", &src, 1, DfOptions::default()).await
    else {
        return;
    };
    let fx = build.ok("single-phase remote ADD");
    assert_image_self_single_layer(&fx.staged).await;
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "dfadd",
        "172.27.1.1",
        "172.27.1.2",
        "AA:FC:00:00:27:12",
    )
    .await
    .expect("the image should serve the file its remote ADD downloaded");
    // Rust.gitignore has ignored cargo's `target` dir since it was written.
    assert!(
        body.contains("target"),
        "the served file is {REMOTE_ADD_URL}: {body:?}"
    );
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: single-phase `ADD {REMOTE_ADD_URL}` built online and served ({} bytes)",
        body.len()
    );
}
