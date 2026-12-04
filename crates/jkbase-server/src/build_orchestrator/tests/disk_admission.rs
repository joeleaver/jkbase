//! Build-disk admission: what a build VM reserves, and a build that can never fit refused
//! before it boots (or takes memory).

use super::*;
use crate::build_disk_budget::{BuildDiskBudget, DiskSample, FixedProbe};
use crate::build_orchestrator::admission::{Drives, disk_need};

const GIB: u64 = 1 << 30;

#[test]
fn a_vm_reserves_every_drive_plus_a_capture_allowance_only_when_captured() {
    let cache = Path::new("/c/rust.img");
    let drives = |cache, seal_captured| Drives {
        scratch_bytes: 16 * GIB,
        output_bytes: 6 * GIB,
        cache,
        seal_captured,
    };
    // Captured at the seal: the cache counts twice (live image + its copy).
    assert_eq!(
        disk_need(&drives(Some(cache), true), 4 * GIB).unwrap(),
        (30 * GIB, 4 * GIB)
    );
    // Live-persisted cache: renamed, never copied.
    assert_eq!(
        disk_need(&drives(Some(cache), false), 4 * GIB).unwrap(),
        (26 * GIB, 0)
    );
    // No cache attached: nothing to capture.
    assert_eq!(disk_need(&drives(None, true), 0).unwrap(), (22 * GIB, 0));
    // Overflow refuses rather than wrapping to a small reservation.
    assert!(disk_need(&drives(Some(cache), true), u64::MAX / 2).is_err());
}

#[tokio::test]
async fn a_build_that_can_never_fit_the_host_disk_is_refused_before_boot_and_memory() {
    use jkbase_control::store::Store;
    let data = scratch_dir("jkb-disk-refused");
    let src = data.join("src");
    let put = |rel: &str, c: &str| {
        let p = src.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, c).unwrap();
    };
    put(
        "jkbase.toml",
        "[project]\nname = \"df\"\n[servers.api]\nsource = \"api\"\nport = 3000\n",
    );
    put("api/package.json", "{\"name\":\"api\"}");
    put("api/index.js", "console.log('hi')");
    std::fs::create_dir_all(data.join("toolchains")).unwrap();
    std::fs::write(data.join("toolchains/node.ext4"), b"not a real image").unwrap();

    let store = Store::open(&data.join("t.redb")).unwrap();
    save_building_record(&store, "df", 1);
    crate::build_orchestrator::onbox::register_project(&store, "df");
    // A memory budget nothing fits: reaching it would fail with ITS error, so the disk message
    // below proves disk was refused first.
    let mem = crate::build_mem_budget::BuildMemBudget::new(0, Duration::from_secs(1));
    let mut deps = host_only_build_deps(&data, store, BuildNetwork::Offline, mem);
    deps.scratch_size_bytes = 4 * GIB;
    deps.output_size_bytes = GIB;
    // 3 GiB of room (8 free, 5 reserved): a 5 GiB VM never fits.
    let disk = Arc::new(BuildDiskBudget::new(
        Arc::new(FixedProbe(Ok(DiskSample {
            free_bytes: 8 * GIB,
            reserve_bytes: 5 * GIB,
        }))),
        Duration::from_secs(5),
    ));
    deps.disk_budget = disk.clone();
    let deps = Arc::new(deps);

    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();
    let err = run_project_build("df".into(), 1, tar_gz(&src), false, Arc::clone(&deps), lock)
        .await
        .expect_err("a build VM bigger than the host disk must be refused");
    let err = format!("{err:#}");
    assert!(err.contains("needs 5.0 GiB of build disk"), "{err}");
    assert!(
        !err.contains("build-memory"),
        "memory was reserved before disk: {err}"
    );
    assert!(
        !err.contains("3.0 GiB") && !err.contains("8.0 GiB"),
        "host detail leaked: {err}"
    );

    let _ = std::fs::remove_dir_all(&data);
}
