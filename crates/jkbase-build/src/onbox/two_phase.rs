//! Two-phase Dockerfile mode (`fetch_stage`, design §4) end to end on a real build VM: phase 1
//! builds the fetch stage online inside the network window, phase 2 builds the rest offline
//! after the seal, for as long as the project's build timeout allows.
//!
//!   cargo test -p jkbase-server --bins --no-run
//!   sudo tools/dev net   # jkbuild0 + firewall (3128+3129) + cgroup
//!   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_ROOTFS=… JKB_AGENT=… \
//!       <test-bin> --ignored --nocapture --test-threads=1 two_phase::
//!
//! Needs KVM + root + dockerfile.ext4 + baselayers + the runtime rootfs + outbound internet.

use super::df_harness::{
    DfOptions, assert_newest_build_all_cache_hits, cached_images, dockerfile_build, fresh_project,
    layer_cache_image, py_server, remote_add_dockerfile, target_reused, write_df_project,
};
use super::*;

/// The tag buildah gives phase 1's fetch-stage image (jkbuild's `jkbuild-fetch:latest`).
const FETCH_IMAGE: &str = "localhost/jkbuild-fetch:latest";

/// A two-phase Rust server: phase 1 (`deps`, online) pulls the images and `cargo fetch`es a
/// real crates.io dependency; phase 2 (offline) compiles against it, then sleeps 630 s.
///
/// The sleep is deliberate, and says so: it stands in for a long compile, so phase 2 crosses
/// the 600 s network window by a known margin on any box (a real compile's length varies with
/// the CPU). It runs after the seal, and records how long it slept and whether the build
/// gateway's proxy was reachable then; the server serves that record, so the test reads
/// phase 2's facts back from the running image.
const LONG_DOCKERFILE: &str = r#"FROM rust:1-slim-bookworm AS deps
WORKDIR /src
COPY Cargo.toml ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo fetch && rm -rf src

FROM deps AS build
COPY src ./src
RUN cargo build --release --offline
RUN start=$(date +%s); sleep 630; end=$(date +%s); \
    if timeout 5 bash -c 'echo > /dev/tcp/172.31.0.1/3129' 2>/dev/null; then net=online; else net=offline; fi; \
    echo "slept=$((end - start)) net=$net" > /phase2.txt

FROM debian:bookworm-slim
COPY --from=build /src/target/release/tpsrv /usr/local/bin/tpsrv
COPY --from=build /phase2.txt /phase2.txt
CMD ["/usr/local/bin/tpsrv"]
"#;

const LONG_CARGO_TOML: &str = "[package]\nname = \"tpsrv\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nitoa = \"1\"\n";

/// Serves `ok <phase 2's record>` on `$PORT`, HTTP/1.0, closing each connection.
const LONG_MAIN_RS: &str = r#"use std::io::{Read, Write};
use std::net::TcpListener;

fn main() {
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".into());
    let record = std::fs::read_to_string("/phase2.txt").unwrap_or_default();
    let body = format!("ok {}", record.trim());
    let listener = TcpListener::bind(format!("0.0.0.0:{port}")).unwrap();
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        let mut len = itoa::Buffer::new();
        let _ = write!(
            stream,
            "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            len.format(body.len())
        );
    }
}
"#;

/// §11 step 7: a two-phase Rust Dockerfile whose phase 2 runs past the 600 s network window
/// builds and serves HTTP 200. The window is production's (600 s), the host's default build
/// timeout is 600 s, and the project's admin-set `build_timeout_secs` (1800) is what lets the
/// VM run on: the build takes longer than the default would allow.
#[tokio::test]
#[ignore = "two-phase dockerfile: KVM + root + dockerfile.ext4 + baselayers + agent + internet + `sudo tools/dev net` (~13 min)"]
async fn two_phase_long_phase_2_builds_and_serves() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let window = Duration::from_secs(600);
    let src = data.join("tplong-src");
    write_df_project(
        &src,
        Some("deps"),
        8080,
        LONG_DOCKERFILE,
        &[
            ("Cargo.toml", LONG_CARGO_TOML),
            ("src/main.rs", LONG_MAIN_RS),
        ],
    );
    fresh_project(&data, "tplong", "onbox-tplong.redb");
    let opts = DfOptions {
        timeout: Duration::from_secs(600),
        fetch_deadline: window,
        build_timeout_secs: Some(1800),
        rebuild: false,
    };
    let Some(build) = dockerfile_build("tplong", "onbox-tplong.redb", &src, 1, opts).await else {
        return;
    };
    let wall = build.wall;
    let fx = build.ok("two-phase long build");
    assert!(
        wall > window,
        "the build must outlast the network window (and the 600 s host default): {wall:?}"
    );
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "tplong",
        "172.27.2.1",
        "172.27.2.2",
        "AA:FC:00:00:27:22",
    )
    .await
    .expect("the two-phase Rust image should serve HTTP 200");
    let record = body
        .strip_prefix("ok slept=")
        .unwrap_or_else(|| panic!("the server reports phase 2's record: {body:?}"));
    let (slept, net) = record
        .split_once(" net=")
        .expect("record is `slept=<s> net=<state>`");
    let slept: u64 = slept.parse().expect("slept seconds");
    assert!(slept >= 630, "phase 2's step slept {slept} s");
    assert_eq!(
        net, "offline",
        "phase 2 runs after the seal: the build gateway is gone"
    );
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: two-phase build ran {wall:?} (window {window:?}); phase 2 slept {slept} s offline; \
         image served {body:?}"
    );
}

/// Phase 1 with a slow step (a 60 s `RUN sleep`, standing in for a slow download) behind a real
/// one (`apk add curl` through the proxy); phase 2 copies the server and runs it.
fn reuse_dockerfile() -> &'static str {
    "FROM python:3.12-alpine AS deps\nRUN apk add --no-cache curl\n\
     RUN sleep 60 && echo warmed > /warmed\n\n\
     FROM deps\nCOPY server.py /server.py\nCMD [\"python3\", \"/server.py\"]\n"
}

/// §11 step 7: a source-only change rebuilds with phase 1 all cache hits. Build 2 changes only
/// the file phase 2 copies; it still boots a build VM, attaches the layer cache build 1 left,
/// and every step image its phase 1 reports is one build 1 made (read from the persisted layer
/// cache), the fetch-stage image is the same, and it is faster by at least the slow step.
#[tokio::test]
#[ignore = "two-phase dockerfile: KVM + root + dockerfile.ext4 + baselayers + agent + internet + `sudo tools/dev net`"]
async fn two_phase_source_change_reuses_phase_1() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let (project, redb) = ("tpreuse", "onbox-tpreuse.redb");
    fresh_project(&data, project, redb);
    let src = data.join("tpreuse-src");
    let v1 = py_server("v1");
    write_df_project(
        &src,
        Some("deps"),
        8080,
        reuse_dockerfile(),
        &[("server.py", &v1)],
    );
    let Some(first) = dockerfile_build(project, redb, &src, 1, DfOptions::default()).await else {
        return;
    };
    let first_wall = first.wall;
    let fx = first.ok("cold two-phase build");
    let _ = std::fs::remove_dir_all(&fx.staged);
    drop(fx);
    let cache = layer_cache_image(&data, project);
    let fetch_image = cached_images(&cache)
        .remove(FETCH_IMAGE)
        .expect("build 1 persisted its fetch-stage image");

    write(src.join("server.py"), &py_server("v2"));
    let second = dockerfile_build(project, redb, &src, 2, DfOptions::default())
        .await
        .expect("the box ran build 1");
    let second_wall = second.wall;
    let fx = second.ok("two-phase rebuild after a source change");
    assert!(
        !target_reused(&fx, project, 2),
        "a changed source builds in a VM"
    );

    let steps = assert_newest_build_all_cache_hits(&cache, "phase 1 of build 2");
    assert!(steps >= 2, "phase 1 reported its two RUN steps: {steps}");
    assert_eq!(
        cached_images(&cache).get(FETCH_IMAGE),
        Some(&fetch_image),
        "build 2's phase 1 produced build 1's fetch-stage image"
    );
    assert!(
        second_wall + Duration::from_secs(45) < first_wall,
        "a phase 1 of cache hits skips the 60 s step: cold {first_wall:?}, rebuild {second_wall:?}"
    );

    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "tpreuse",
        "172.27.3.1",
        "172.27.3.2",
        "AA:FC:00:00:27:32",
    )
    .await
    .expect("the rebuilt image should serve HTTP 200");
    assert_eq!(body, "v2", "phase 2 built the changed source");
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: source-only change: phase 1 all cache hits ({steps} step images, fetch image \
         {fetch_image}); cold {first_wall:?} -> rebuild {second_wall:?}; serves {body:?}"
    );
}

/// §11 step 7 / §4.4: a phase-2 step that needs the network fails offline, and the error names
/// the step (curl is installed in phase 1, so only the network is missing).
#[tokio::test]
#[ignore = "two-phase dockerfile: KVM + root + dockerfile.ext4 + internet + `sudo tools/dev net`"]
async fn two_phase_offline_fetch_in_phase_2_names_the_step() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    fresh_project(&data, "tpcurl", "onbox-tpcurl.redb");
    let src = data.join("tpcurl-src");
    write_df_project(
        &src,
        Some("deps"),
        8080,
        "FROM alpine:3.20 AS deps\nRUN apk add --no-cache curl\n\n\
         FROM deps\nRUN curl -sSf https://example.com -o /page\nCMD [\"true\"]\n",
        &[],
    );
    let Some(build) =
        dockerfile_build("tpcurl", "onbox-tpcurl.redb", &src, 1, DfOptions::default()).await
    else {
        return;
    };
    let err = build.err("phase 2 downloading offline");
    assert!(
        err.contains("phase 2 (offline) failed at `")
            && err.contains("RUN curl -sSf https://example.com -o /page`"),
        "the error names the offline step: {err}"
    );
    assert!(
        err.contains("the network is sealed after the fetch stage `deps`"),
        "the error says why: {err}"
    );
    println!("PASS: offline RUN curl in phase 2 failed naming its step");
}

/// §11 step 7 / §4.4: a phase 1 still running at the end of the network window fails with the
/// window message. The harness sets the window (`BuildDeps::fetch_deadline`, which the host
/// passes to the guest as `jkbase.fetch_deadline`) to 60 s instead of production's 600 s, so
/// the test takes about a minute; the code path is the same.
#[tokio::test]
#[ignore = "two-phase dockerfile: KVM + root + dockerfile.ext4 + internet + `sudo tools/dev net`"]
async fn two_phase_phase_1_past_the_window_fails_with_the_window_message() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    fresh_project(&data, "tpwin", "onbox-tpwin.redb");
    let src = data.join("tpwin-src");
    write_df_project(
        &src,
        Some("deps"),
        8080,
        "FROM alpine:3.20 AS deps\nRUN sleep 300\n\nFROM deps\nCMD [\"true\"]\n",
        &[],
    );
    let opts = DfOptions {
        fetch_deadline: Duration::from_secs(60),
        ..DfOptions::default()
    };
    let Some(build) = dockerfile_build("tpwin", "onbox-tpwin.redb", &src, 1, opts).await else {
        return;
    };
    let wall = build.wall;
    let err = build.err("phase 1 past the window");
    assert!(
        err.contains("fetch stage `deps` exceeded the 60 s network window"),
        "the window message: {err}"
    );
    assert!(
        err.contains("RUN sleep 300`"),
        "the guest names the step the window cut off: {err}"
    );
    assert!(
        wall < Duration::from_secs(240),
        "the build stops at the window, not when the step would end: {wall:?}"
    );
    println!("PASS: phase 1 past a 60 s window failed in {wall:?} with the window message");
}

/// Design §4.6: two-phase mode refuses a remote `ADD` in any stage before it pulls or builds
/// anything; the single-phase build of the same Dockerfile succeeds
/// (`dockerfile::dockerfile_single_phase_remote_add_builds`).
#[tokio::test]
#[ignore = "two-phase dockerfile: KVM + root + dockerfile.ext4 + `sudo tools/dev net`"]
async fn two_phase_remote_add_is_refused() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    fresh_project(&data, "tpadd", "onbox-tpadd.redb");
    let src = data.join("tpadd-src");
    write_df_project(&src, Some("deps"), 8080, &remote_add_dockerfile(), &[]);
    let Some(build) =
        dockerfile_build("tpadd", "onbox-tpadd.redb", &src, 1, DfOptions::default()).await
    else {
        return;
    };
    let err = build.err("two-phase remote ADD");
    assert!(
        err.contains(&format!(
            "`ADD {} /www/index.html`: {:?} is a remote source",
            super::df_harness::REMOTE_ADD_URL,
            super::df_harness::REMOTE_ADD_URL
        )),
        "the remote-ADD refusal names the instruction: {err}"
    );
    assert!(
        !err.contains("buildah pull"),
        "refused before anything was pulled: {err}"
    );
    println!("PASS: two-phase remote ADD refused before any pull");
}
