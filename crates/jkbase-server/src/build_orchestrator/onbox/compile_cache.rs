//! The Rust compile cache on a real build VM (`rust-compile-cache-design.md`), timed: a cold
//! build promotes `cc-{target}.img`; an unchanged rebuild recompiles nothing; a one-line change
//! recompiles only the app crate and SERVES the change; an image corrupted at rest is dropped
//! and the build runs cold and succeeds.
//!
//!   cargo test -p jkbase-server --no-run
//!   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… JKB_ROOTFS=… \
//!       <test-bin> --ignored --nocapture --test-threads=1 rust_compile_cache_cold_then_warm

use super::*;
use crate::build_orchestrator::warm_cache::lineage::meta_path;
use std::time::Instant;

// Short: it names the jail chroot (`bj-{id}`).
const PROJECT: &str = "ccfix";
const REDB: &str = "onbox-ccache.redb";

const CARGO_TOML: &str = "[package]\nname = \"ccfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
[dependencies]\naxum = \"0.7\"\ntokio = { version = \"1\", features = [\"rt-multi-thread\", \"macros\", \"net\"] }\n\
serde = { version = \"1\", features = [\"derive\"] }\nserde_json = \"1\"\n";

fn main_rs(body: &str) -> String {
    format!(
        "use axum::{{routing::get, Router}};\n\n\
         #[derive(serde::Serialize)]\nstruct Hello {{ msg: &'static str }}\n\n\
         #[tokio::main]\nasync fn main() {{\n    \
             let app = Router::new()\n        \
                 .route(\"/\", get(|| async {{ \"{body}\" }}))\n        \
                 .route(\"/json\", get(|| async {{ axum::Json(Hello {{ msg: \"{body}\" }}) }}));\n    \
             let l = tokio::net::TcpListener::bind(\"0.0.0.0:3000\").await.unwrap();\n    \
             axum::serve(l, app).await.unwrap();\n}}\n"
    )
}

struct Built {
    fx: BuildFixture,
    secs: f64,
    log: String,
}

/// One forced (VM-booting) build of the fixture.
async fn build(src: &Path, build_id: u64) -> Option<Built> {
    build_in(PROJECT, REDB, src, build_id).await
}

/// Build-log lines naming the compile cache's path ([`jkbuild`'s `compile_cache::report`]).
const COLD_NEW: &str = "jkbuild: compile cache: cold (no earlier build to reuse)";
const WARM: &str = "jkbuild: compile cache: warm (reusing target/ from an earlier build)";
const SAVED: &str = "jkbuild: compile cache: flushed for the next build";

/// `b`'s build log has every one of `lines`.
fn says(b: &Built, lines: &[&str]) {
    for l in lines {
        assert!(b.log.contains(l), "build log lacks {l:?}:\n{}", b.log);
    }
}

async fn build_in(project: &str, redb: &str, src: &Path, build_id: u64) -> Option<Built> {
    let start = Instant::now();
    let fx = networked_lang_build_opts(
        project,
        redb,
        "rust.ext4",
        src,
        BuildTuning {
            vcpu: 4,
            guest_mem_mib: 4096,
            cgroup_mem_mib: 4608,
            cgroup_cpu_max: "400000 100000",
            scratch_mib: 4096,
            output_mib: 256,
            timeout_secs: 900,
            fetch_deadline_secs: 300,
        },
        build_id,
        true,
    )
    .await?
    .expect("rust build should succeed");
    let secs = start.elapsed().as_secs_f64();
    let record = fx.store.get_build(project, build_id).unwrap().expect("build record");
    eprintln!("[ccache] {project} build {build_id}: {secs:.1}s wall; notes {:?}", record.notes);
    let log = record.log_tail.clone();
    Some(Built { fx, secs, log })
}

fn cc_image(cache_dir: &Path) -> PathBuf {
    std::fs::read_dir(cache_dir)
        .expect("buildcache dir")
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("cc-") && n.ends_with(".img"))
        })
        .expect("a promoted cc-*.img")
}

async fn serves(b: &Built, want: &str) {
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&b.fx) else {
        panic!("set JKB_BASELAYERS + JKB_AGENT to check what the warm build serves");
    };
    let body = boot_layered_and_curl(
        &b.fx, &store_dir, &agent_bin, "ccfix", "172.26.0.1", "172.26.0.2", "AA:FC:00:00:26:02",
    )
    .await
    .expect("the built app serves HTTP 200");
    assert_eq!(body.trim(), want);
}

#[tokio::test]
#[ignore = "needs KVM + root + internet + build bridge + a rust.ext4 with the compile-cache jkbuild-init"]
async fn rust_compile_cache_cold_then_warm() {
    let _ = tracing_subscriber::fmt().with_max_level(tracing::Level::INFO).with_test_writer().try_init();
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let _ = std::fs::remove_file(data.join(REDB));
    let cache_dir = data.join("buildcache").join(PROJECT);
    let _ = std::fs::remove_dir_all(&cache_dir);
    let src = data.join("ccache-fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    write_lang_manifest(&src, PROJECT, "rust");
    write(src.join("server/Cargo.toml"), CARGO_TOML);
    write(src.join("server/src/main.rs"), &main_rs("hello one"));

    // Cargo's per-crate lines reach neither the build log nor the console, so reuse shows as
    // time (a warm build skips the whole dependency graph) and correctness as what is served.
    // The build log names the path each build took (the only record of it on a live host).
    // 1. Cold: the compile cache is promoted with its record.
    let Some(b1) = build(&src, 1).await else { return };
    says(&b1, &[COLD_NEW, SAVED]);
    let image = cc_image(&cache_dir);
    let meta1 = std::fs::read(meta_path(&image)).expect("promoted with a .meta");
    let cold = b1.secs;
    drop(b1);

    // 2. Unchanged rebuild: the dependency graph is reused.
    let b2 = build(&src, 2).await.expect("warm rebuild");
    let warm = b2.secs;
    says(&b2, &[WARM, SAVED]);
    assert!(warm < cold * 0.6, "a warm build skips the deps: cold {cold:.1}s, warm {warm:.1}s");
    drop(b2);

    // 3. One-line change: still warm, and the change is what's served.
    write(src.join("server/src/main.rs"), &main_rs("hello two"));
    let b3 = build(&src, 3).await.expect("warm build with a change");
    let changed = b3.secs;
    says(&b3, &[WARM, SAVED]);
    assert!(changed < cold * 0.6, "a one-line change stays warm: cold {cold:.1}s, {changed:.1}s");
    serves(&b3, "hello two").await;
    let _ = std::fs::remove_dir_all(&b3.fx.staged);
    drop(b3);

    // 4. Corrupt the image at rest (the ext4 superblock is always allocated): the extent hash
    //    no longer matches, the image is dropped, and the build runs cold, succeeds, and
    //    promotes a fresh image.
    {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new().write(true).open(&image).unwrap();
        f.write_all_at(b"\xde\xad\xbe\xef", 1024 + 64).unwrap();
    }
    let b4 = build(&src, 4).await.expect("a corrupted cache still builds");
    let recold = b4.secs;
    says(&b4, &[COLD_NEW, SAVED]);
    assert!(recold > warm * 1.5, "the corrupt cache was dropped: warm {warm:.1}s, now {recold:.1}s");
    let meta4 = std::fs::read(meta_path(&cc_image(&cache_dir))).expect("re-promoted");
    assert_ne!(meta1, meta4, "a fresh image, not the corrupted one");
    drop(b4);

    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&cache_dir);
    let _ = std::fs::remove_file(data.join(REDB));
    println!(
        "PASS: compile cache — cold {cold:.1}s, warm unchanged {warm:.1}s, warm one-line change \
         {changed:.1}s (serves the change), corrupt→cold {recold:.1}s"
    );
}

/// A build script that writes generated code INTO the source tree (design §4.3): each build gets
/// a fresh workspace without the generated file while the cache holds the script's run as fresh,
/// so the warm compile fails. It must retry cold and build, and the next build must go straight
/// to cold (the cache is marked cold-only) — never a failed deploy.
#[tokio::test]
#[ignore = "needs KVM + root + internet + build bridge + a rust.ext4 with the compile-cache jkbuild-init"]
async fn rust_compile_cache_survives_a_build_script_writing_into_src() {
    const GEN_PROJECT: &str = "ccgen";
    const GEN_REDB: &str = "onbox-ccache-gen.redb";
    const RETRY: &str = "retrying once from a cold one";
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let _ = std::fs::remove_file(data.join(GEN_REDB));
    let _ = std::fs::remove_dir_all(data.join("buildcache").join(GEN_PROJECT));
    let src = data.join("ccache-gen-fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    write_lang_manifest(&src, GEN_PROJECT, "rust");
    write(
        src.join("server/Cargo.toml"),
        "[package]\nname = \"ccgen\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        src.join("server/build.rs"),
        "fn main() {\n    println!(\"cargo:rerun-if-changed=build.rs\");\n    \
         std::fs::write(\"src/gen.rs\", \"pub const MSG: &str = \\\"generated\\\";\\n\").unwrap();\n}\n",
    );
    write(
        src.join("server/src/main.rs"),
        "mod gen;\nfn main() { println!(\"{}\", gen::MSG); }\n",
    );

    let Some(b1) = build_in(GEN_PROJECT, GEN_REDB, &src, 1).await else { return };
    assert!(!b1.log.contains(RETRY), "a cold build has nothing to retry");
    drop(b1);
    let b2 = build_in(GEN_PROJECT, GEN_REDB, &src, 2).await.expect("warm build falls back cold");
    assert!(b2.log.contains(RETRY), "the warm compile failed and was retried cold:\n{}", b2.log);
    says(&b2, &[WARM, "jkbuild: compile cache: cold (retrying after the warm compile failed)", SAVED]);
    drop(b2);
    let b3 = build_in(GEN_PROJECT, GEN_REDB, &src, 3).await.expect("third build");
    assert!(!b3.log.contains(RETRY), "cold-only: no doomed warm attempt:\n{}", b3.log);
    says(&b3, &["jkbuild: compile cache: cold (this app builds cold", SAVED]);
    eprintln!("PASS: a build script writing into src/ retries cold once, then builds cold-only");
    let _ = std::fs::remove_dir_all(&src);
}
