//! Collection and reuse write only what they have charged, and keep it charged while it
//! exists: a failed collection's partial artifact stays reserved until the job's trees are gone,
//! a reused site's tarball can't expand past the target's cap, an upload that unpacks past the
//! project's storage quota is refused before it is written, and a precompiled module can't grow
//! past what was charged for it.

use super::*;
use crate::build_cache::{CacheEntry, CachedArtifact};
use crate::build_disk_budget::BuildDiskBudget;
use crate::build_orchestrator::collect::{collect_artifact, precompile_function};
use crate::build_orchestrator::reuse::reuse_artifact;
use crate::build_orchestrator::workspace::{JobDisk, TargetWrites};
use std::io::Read as _;

const MIB: u64 = 1 << 20;

/// A `.tar.gz` of `files` (path, size in zero bytes): a few KiB however large they are.
fn tar_gz_of(files: &[(&str, usize)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let mut tar = tar::Builder::new(gz);
    for (path, size) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(*size as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, path, std::io::repeat(0).take(*size as u64))
            .unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn only_target(toml: &str) -> (ProjectConfig, TargetSpec) {
    let config: ProjectConfig = toml::from_str(toml).unwrap();
    let spec = enumerate_targets(&config).pop().unwrap();
    (config, spec)
}

/// Blocker 2: a server build whose app layer fails its digest check has already been dumped
/// into the staged deployment. Those bytes stay reserved — by the job, once the target is
/// done — until the job's trees are deleted, not released while they sit on disk.
#[test]
fn a_failed_collections_bytes_stay_reserved_until_the_job_is_gone() {
    let dir = scratch_dir("jkb-collect-fail");
    let out = dir.join("out");
    let blob = format!("sha256-{}.erofs", "a".repeat(64));
    std::fs::create_dir_all(out.join("layers")).unwrap();
    std::fs::write(out.join("layers").join(&blob), vec![1u8; 3 * MIB as usize]).unwrap();
    let index = serde_json::json!({
        "schema": 1,
        "target": "server",
        "layers": [{"name": "app", "digest": format!("sha256:{}", "a".repeat(64)),
                    "role": "app", "media": "erofs", "file": blob, "size": 3 * MIB}],
    });
    std::fs::write(out.join("layers/index.json"), index.to_string()).unwrap();
    let img = dir.join("output.img");
    build_ro_ext4_from_dir(
        &out,
        &img,
        8,
        jkbase_orch::host_io::IoClass::unplaced_build(),
    )
    .expect("mkfs.ext4 (e2fsprogs) is required");

    let (config, spec) =
        only_target("[project]\nname = \"x\"\n[servers.api]\nsource = \"api\"\nport = 3000\n");
    let vm = BuildDiskBudget::unlimited();
    let job = JobDisk::for_test_with(&dir.join("job"), &vm, 32 * MIB, None);
    let mut w = TargetWrites::new(job.clone(), 16 * MIB);
    let Err(err) = collect_artifact(
        &img,
        "tag",
        &config,
        &spec,
        None,
        None,
        &jkbase_orch::host_io::BuildIo::unplaced(),
        &mut w,
    ) else {
        panic!("a layer that fails its digest check must fail collection");
    };
    assert!(format!("{err:#}").contains("digest mismatch"), "{err:#}");
    drop(w);
    let dumped = job.staged().join("_layers").join(&blob);
    assert!(dumped.exists(), "the dumped layer is still on disk");
    assert!(
        job.charged() >= 3 * MIB,
        "so it is still charged to the job ({} bytes)",
        job.charged()
    );
    assert!(
        job.held() >= job.charged() && vm.held() == job.held(),
        "whose reservation is held"
    );
    assert!(
        vm.held() < 32 * MIB,
        "only the cap it didn't use is given back"
    );
    drop(job);
    assert!(!dumped.exists());
    assert_eq!(vm.held(), 0, "released once the staged tree is gone");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Blocker 3: a build-cache reuse untars a site's tarball. It is charged entry by entry and
/// capped at the target's output-drive size, so a cached bomb stops there.
#[test]
fn a_reused_sites_tarball_cannot_expand_past_the_targets_cap() {
    let dir = scratch_dir("jkb-reuse-bomb");
    let entry_dir = dir.join("entry");
    std::fs::create_dir_all(&entry_dir).unwrap();
    std::fs::write(
        entry_dir.join("static.tar.gz"),
        tar_gz_of(&[("index.html", 10), ("big.bin", 256 << 20)]),
    )
    .unwrap();
    let entry: CacheEntry = serde_json::from_value(serde_json::json!({
        "version": 1, "key": "k", "artifact": {"kind": "static"}, "files": {},
    }))
    .unwrap();
    assert!(matches!(entry.artifact, CachedArtifact::Static));
    let (config, spec) =
        only_target("[project]\nname = \"x\"\n[sites.web]\nbuild = \"trunk\"\nsource = \"web\"\n");
    assert_eq!(spec.kind, TargetKind::Static);
    let job = JobDisk::for_test(&dir.join("job"));
    let mut w = TargetWrites::new(job.clone(), MIB);
    let err = reuse_artifact(&entry, &entry_dir, "tag", &config, &spec, &mut w).unwrap_err();
    assert!(format!("{err:#}").contains("output drive"), "{err:#}");
    assert!(w.charged() <= MIB);
    let tree = job.workspace().join("tag.static-tree");
    assert!(!tree.join("big.bin").exists() && !job.staged().join("big.bin").exists());
    drop((w, job));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Blocker 1, end to end: an upload that unpacks past the project's storage quota fails the
/// deploy with nothing past it written, and every reservation is returned.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_that_unpacks_past_the_storage_quota_is_refused() {
    let data = scratch_dir("jkb-upload-bomb");
    std::fs::create_dir_all(&data).unwrap();
    let store = jkbase_control::store::Store::open(&data.join("t.redb")).unwrap();
    save_building_record(&store, "bomb", 1);
    crate::build_orchestrator::onbox::register_project(&store, "bomb");
    let mut quota = store.get_quota("bomb").unwrap();
    quota.storage_bytes_max = 8 * MIB;
    store.set_quota("bomb", &quota).unwrap();
    let deps = host_only_deps(
        &data,
        store,
        BuildNetwork::Offline,
        crate::build_mem_budget::BuildMemBudget::unlimited(),
    );
    let upload = {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        let mut tar = tar::Builder::new(gz);
        let toml = b"[project]\nname = \"bomb\"\n[hosting]\npublic = \".\"\n";
        let mut h = tar::Header::new_gnu();
        h.set_size(toml.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, "jkbase.toml", &toml[..]).unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_size(256 << 20);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, "zeros.bin", std::io::repeat(0).take(256 << 20))
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    };
    assert!(upload.len() < 4 * MIB as usize, "a small upload");
    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();
    let err = run_project_build("bomb".into(), 1, upload, BuildOptions::default(), deps.clone(), lock)
        .await
        .expect_err("the bomb must be refused");
    assert!(format!("{err:#}").contains("storage quota"), "{err:#}");
    assert_eq!(deps.disk_budget.held(), 0, "nothing was reserved");
    assert!(
        !data.join("builds/bomb/1").exists(),
        "refused by the survey, before the workspace was made"
    );
    assert!(!data.join("hosting/bomb/.staging-build-1").exists());
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn a_precompiled_module_cannot_grow_past_its_cap() {
    let root = scratch_dir("jkb-cwasm");
    std::fs::create_dir_all(&root).unwrap();
    // A stand-in agent: `--precompile <wasm> <cwasm>` writes 1 MiB to the cwasm.
    let agent = root.join("agent.sh");
    std::fs::write(&agent, "#!/bin/sh\nhead -c 1048576 /dev/zero > \"$3\"\n").unwrap();
    std::fs::set_permissions(&agent, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let (wasm, cwasm) = (root.join("f.wasm"), root.join("f.cwasm"));
    std::fs::write(&wasm, b"\0asm").unwrap();

    precompile_function(
        &jkbase_orch::host_io::BuildIo::unplaced(),
        &agent,
        &wasm,
        &cwasm,
        2 << 20,
    );
    assert_eq!(
        std::fs::metadata(&cwasm).unwrap().len(),
        1 << 20,
        "under the cap it is kept"
    );
    std::fs::remove_file(&cwasm).unwrap();

    precompile_function(
        &jkbase_orch::host_io::BuildIo::unplaced(),
        &agent,
        &wasm,
        &cwasm,
        64 << 10,
    );
    assert!(
        !cwasm.exists(),
        "over the cap the write fails and the module is dropped"
    );
    let _ = std::fs::remove_dir_all(&root);
}
