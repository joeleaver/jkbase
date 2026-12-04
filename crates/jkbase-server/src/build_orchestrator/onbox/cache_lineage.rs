//! P0-BC-1 / P0-BC-2 on a real build VM: the orchestrator promotes the seal-captured Rust cache
//! with a `.meta` naming the project's generation, a second build re-attaches that lineage, and a
//! delete + re-register of the slug (new generation) never inherits it. A stray meta-less image
//! (what a failed `buildcache/{id}` purge or a pre-`.meta` host leaves) is dropped, not used.
//! The per-target artifact cache (`targets/`) follows the same rule: an unchanged rebuild of the
//! same incarnation is a reuse, the re-registered slug's byte-identical deploy is NOT.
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
/// before returning so the next build — or the test — can reopen the redb. The source never
/// changes, so `rebuild` is what makes a build boot a VM (and attach the warm cache) rather than
/// reuse the target's artifact. Returns whether the target was a per-target reuse.
async fn build(src: &Path, build_id: u64, rebuild: bool) -> Option<bool> {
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
        rebuild,
    )
    .await?
    .expect("rust build should succeed");
    let _ = std::fs::remove_dir_all(&fx.staged);
    let record = fx.store.get_build(PROJECT, build_id).unwrap().expect("build record");
    assert_eq!(record.targets.len(), 1, "the fixture has one target");
    Some(record.targets[0].cache_hit)
}

/// The generations recorded in this project's per-target entries.
fn target_generations(cache_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for tag in std::fs::read_dir(cache_dir.join("targets")).into_iter().flatten().flatten() {
        for entry in std::fs::read_dir(tag.path()).into_iter().flatten().flatten() {
            let json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(entry.path().join("entry.json")).unwrap()).unwrap();
            out.push(json["generation"].as_str().expect("entry records a generation").to_string());
        }
    }
    out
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
    if build(&src, 1, true).await.is_none() {
        return;
    }
    let gen1 = generation(&data);
    let m1 = read_meta(&image);
    assert_eq!(m1.generation, gen1, "promoted under the project's generation");
    assert!(std::fs::metadata(&image).unwrap().len() > 1024, "the stray was replaced by a real capture");
    eprintln!("[lineage] build 1: generation={gen1} cold_since={}", m1.cold_since);

    // Build 2: warm; the lineage carries over (cold_since unchanged).
    assert!(!build(&src, 2, true).await.expect("rebuild"), "a forced rebuild boots a VM");
    let m2 = read_meta(&image);
    assert_eq!(m2, m1, "a rebuild re-attaches and re-promotes the same lineage");
    eprintln!("[lineage] build 2: lineage kept");

    // Build 3: unchanged, not forced — the same incarnation reuses its own artifact.
    assert!(build(&src, 3, false).await.expect("reuse"), "same generation, same inputs → reuse");
    assert_eq!(target_generations(&cache_dir), vec![gen1.clone()]);
    eprintln!("[lineage] build 3: per-target reuse within the incarnation");

    // Delete + re-register the slug (as DELETE + POST /projects would, with the purge failed:
    // the cache dir is left in place). The new project must not inherit it.
    {
        let store = Store::open(&data.join(REDB)).unwrap();
        assert!(store.delete_project(PROJECT).unwrap());
    }
    std::thread::sleep(Duration::from_secs(1)); // a fresh lineage gets a later cold_since
    // NOT forced: byte-identical inputs, so only the generation stops a reuse of the old
    // tenant's artifact.
    let reused = build(&src, 4, false).await.expect("build after slug reuse");
    let gen4 = generation(&data);
    assert_ne!(gen4, gen1, "a re-registered slug gets a new generation");
    assert!(!reused, "the old incarnation's per-target artifact was not reused");
    assert_eq!(target_generations(&cache_dir), vec![gen4.clone()], "and its entry is gone");
    let m4 = read_meta(&image);
    assert_eq!(m4.generation, gen4);
    assert!(m4.cold_since > m1.cold_since, "the old lineage was dropped, not inherited");
    eprintln!("[lineage] build 4 after slug reuse: generation={gen4} cold_since={}", m4.cold_since);

    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&cache_dir);
    let _ = std::fs::remove_file(data.join(REDB));
    println!("PASS: rust cache lineage + per-target reuse kept across rebuilds, dropped on slug reuse and for a meta-less stray");
}
