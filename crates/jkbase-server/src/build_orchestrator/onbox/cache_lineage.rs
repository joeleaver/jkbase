//! P0-BC-1 / P0-BC-2 on a real build VM: the orchestrator promotes the seal-captured Rust cache
//! with a `.meta` naming the project's generation, a second build re-attaches that lineage, and a
//! delete + re-register of the slug (new generation) never inherits it. A stray meta-less image
//! (what a failed `buildcache/{id}` purge or a pre-`.meta` host leaves) is dropped, not used.
//!
//!   cargo test -p jkbase-server --no-run
//!   sudo env JKB_DATA=… JKB_FC_RELEASE=… <test-bin> --ignored --nocapture \
//!       rust_cache_lineage_survives_rebuilds_not_slug_reuse

use super::*;
use crate::build_orchestrator::warm_cache::lineage::{CacheMeta, meta_path};

// Short: it names the jail chroot (`bj-{id}`), and the VM socket path must stay under SUN_LEN.
const PROJECT: &str = "lfix";
const REDB: &str = "onbox-lineage.redb";

/// One networked Rust build of the tiny fixture; the fixture (and its store handle) is dropped
/// before returning so the next build — or the test — can reopen the redb. Always `rebuild`:
/// the source never changes, and per-target reuse would otherwise skip the build VM (and with
/// it the warm cache) on every build after the first.
async fn build(src: &Path, build_id: u64) -> Option<()> {
    let fx = networked_lang_build_opts(
        PROJECT,
        REDB,
        "rust.ext4",
        src,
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
        build_id,
        true,
    )
    .await?
    .expect("rust build should succeed");
    let _ = std::fs::remove_dir_all(&fx.staged);
    Some(())
}

fn read_meta(image: &Path) -> CacheMeta {
    serde_json::from_slice(&std::fs::read(meta_path(image)).expect("promotion wrote a .meta"))
        .expect(".meta parses")
}

fn generation(data: &Path) -> String {
    Store::open(&data.join(REDB)).unwrap().project_generation(PROJECT).unwrap().unwrap()
}

#[tokio::test]
#[ignore = "needs KVM + root + internet + build bridge + a current rust.ext4"]
async fn rust_cache_lineage_survives_rebuilds_not_slug_reuse() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let _ = std::fs::remove_file(data.join(REDB));
    let cache_dir = data.join("buildcache").join(PROJECT);
    let _ = std::fs::remove_dir_all(&cache_dir);
    let image = cache_dir.join("rust.sealcap.img");

    let src = data.join("lineage-fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    write_lang_manifest(&src, PROJECT, "rust");
    write(
        src.join("server/Cargo.toml"),
        "[package]\nname = \"lfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ntiny_http = \"0.12\"\n",
    );
    write(
        src.join("server/src/main.rs"),
        "fn main() {\n    let server = tiny_http::Server::http((\"0.0.0.0\", 3000)).unwrap();\n    for req in server.incoming_requests() {\n        let _ = req.respond(tiny_http::Response::from_string(\"ok\\n\"));\n    }\n}\n",
    );

    // A stray image with no `.meta`: attach must delete it and start a fresh lineage.
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(&image, b"not a cache this project's generation ever promoted").unwrap();

    // Build 1: cold; promotion records this project's generation.
    if build(&src, 1).await.is_none() {
        return;
    }
    let gen1 = generation(&data);
    let m1 = read_meta(&image);
    assert_eq!(m1.generation, gen1, "promoted under the project's generation");
    assert!(std::fs::metadata(&image).unwrap().len() > 1024, "the stray was replaced by a real capture");
    eprintln!("[lineage] build 1: generation={gen1} cold_since={}", m1.cold_since);

    // Build 2: warm; the lineage carries over (cold_since unchanged).
    build(&src, 2).await.expect("rebuild");
    let m2 = read_meta(&image);
    assert_eq!(m2, m1, "a rebuild re-attaches and re-promotes the same lineage");
    eprintln!("[lineage] build 2: lineage kept");

    // Delete + re-register the slug (as DELETE + POST /projects would, with the purge failed:
    // the cache dir is left in place). The new project must not inherit it.
    {
        let store = Store::open(&data.join(REDB)).unwrap();
        assert!(store.delete_project(PROJECT).unwrap());
    }
    std::thread::sleep(Duration::from_secs(1)); // a fresh lineage gets a later cold_since
    build(&src, 3).await.expect("build after slug reuse");
    let gen3 = generation(&data);
    let m3 = read_meta(&image);
    assert_ne!(gen3, gen1, "a re-registered slug gets a new generation");
    assert_eq!(m3.generation, gen3);
    assert!(m3.cold_since > m1.cold_since, "the old lineage was dropped, not inherited");
    eprintln!("[lineage] build 3 after slug reuse: generation={gen3} cold_since={}", m3.cold_since);

    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&cache_dir);
    let _ = std::fs::remove_file(data.join(REDB));
    println!("PASS: rust cache lineage kept across rebuilds, dropped on slug reuse and for a meta-less stray");
}
