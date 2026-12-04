//! Build-disk admission: what a build VM reserves, a build that can never fit refused before it
//! boots (or takes memory), nothing guest-sized written before admission, and the capture
//! bound handed to the VM.

use super::*;
use crate::build_disk_budget::{BuildDiskBudget, DiskSample, FixedProbe};
use crate::build_orchestrator::admission::{DiskNeed, Drives, admit, disk_need};
use crate::fair_admission::Group;

const GIB: u64 = 1 << 30;

#[test]
fn a_vm_reserves_every_drive_its_source_image_and_both_allowances() {
    let cache = Path::new("/c/rust.img");
    let drives = |cache, seal_captured| Drives {
        scratch_bytes: 16 * GIB,
        output_bytes: 6 * GIB,
        source_bytes: GIB,
        console_log_bytes: 2 << 20,
        cache,
        seal_captured,
    };
    // Plus the console log (2 MiB, guest-filled) and two blocks of its rounding.
    let log = (2 << 20) + 2 * crate::build_orchestrator::workspace::BLOCK;
    let need = |total: u64, capture_allowance| DiskNeed {
        total: total + log,
        capture_allowance,
        // Collection may copy up to a whole output drive out of the output image.
        collect_allowance: 6 * GIB,
    };
    // Captured at the seal: the cache counts twice (live image + its copy). 16 scratch + 6
    // output + 1 source + 4 cache + 4 capture + 6 collection.
    assert_eq!(
        disk_need(&drives(Some(cache), true), 4 * GIB).unwrap(),
        need(37 * GIB, 4 * GIB)
    );
    // Live-persisted cache: renamed, never copied.
    assert_eq!(
        disk_need(&drives(Some(cache), false), 4 * GIB).unwrap(),
        need(33 * GIB, 0)
    );
    // No cache attached: nothing to capture.
    assert_eq!(
        disk_need(&drives(None, true), 0).unwrap(),
        need(29 * GIB, 0)
    );
    // Overflow refuses rather than wrapping to a small reservation.
    assert!(disk_need(&drives(Some(cache), true), u64::MAX / 2).is_err());
}

#[tokio::test]
async fn a_build_that_can_never_fit_the_host_disk_is_refused_before_boot_and_memory() {
    let data = scratch_dir("jkb-disk-refused");
    let store = one_server_project(&data, "df");
    // A memory budget nothing fits: reaching it would fail with ITS error, so the disk message
    // below proves disk was refused first.
    let mem = crate::build_mem_budget::BuildMemBudget::new(0, Duration::from_secs(1));
    let mut deps = host_only_build_deps(&data, store, BuildNetwork::Offline, mem);
    deps.scratch_size_bytes = 4 * GIB;
    deps.output_size_bytes = GIB;
    // 3 GiB of room (8 free, 5 reserved): a 6 GiB VM never fits.
    let disk = Arc::new(BuildDiskBudget::with_resample(
        Arc::new(FixedProbe(Ok(DiskSample {
            free_bytes: 8 * GIB,
            reserve_bytes: 5 * GIB,
        }))),
        Duration::from_secs(5),
        // A misfit is refused once it persists a re-sample.
        Duration::from_millis(10),
    ));
    deps.disk_budget = disk.clone();
    let deps = Arc::new(deps);

    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();
    let err = run_project_build(
        "df".into(),
        1,
        tar_gz(&data.join("src")),
        false,
        Arc::clone(&deps),
        lock,
    )
    .await
    .expect_err("a build VM bigger than the host disk must be refused");
    let err = format!("{err:#}");
    // 4 scratch + 1 output + 1 collection + the ~17 MiB source image.
    assert!(err.contains("needs 6.0 GiB of build disk"), "{err}");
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

/// A one-server project in `data/src`, its store registered, ready for `run_project_build`.
fn one_server_project(data: &Path, project: &str) -> jkbase_control::store::Store {
    use jkbase_control::store::Store;
    let src = data.join("src");
    let put = |rel: &str, c: &str| {
        let p = src.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, c).unwrap();
    };
    put(
        "jkbase.toml",
        &format!("[project]\nname = \"{project}\"\n[servers.api]\nsource = \"api\"\nport = 3000\n"),
    );
    put("api/package.json", "{\"name\":\"api\"}");
    put("api/index.js", "console.log('hi')");
    std::fs::create_dir_all(data.join("toolchains")).unwrap();
    std::fs::write(data.join("toolchains/node.ext4"), b"not a real image").unwrap();
    let store = Store::open(&data.join("t.redb")).unwrap();
    save_building_record(&store, project, 1);
    crate::build_orchestrator::onbox::register_project(&store, project);
    store
}

#[tokio::test]
async fn a_target_waiting_for_build_disk_has_written_no_source_image() {
    let data = scratch_dir("jkb-disk-wait");
    let store = one_server_project(&data, "w");
    let mut deps = host_only_build_deps(
        &data,
        store,
        BuildNetwork::Offline,
        crate::build_mem_budget::BuildMemBudget::unlimited(),
    );
    deps.scratch_size_bytes = 4 * GIB;
    deps.output_size_bytes = GIB;
    // 100 GiB of room, 95 of it held by another tenant: this target's ~6 GiB waits.
    let disk = Arc::new(BuildDiskBudget::new(
        Arc::new(FixedProbe(Ok(DiskSample {
            free_bytes: 100 * GIB,
            reserve_bytes: 0,
        }))),
        Duration::from_secs(3600),
    ));
    let other = disk
        .reserve(
            "tenant:other",
            crate::build_disk_budget::DiskHolder::BuildVm(None),
            95 * GIB,
        )
        .await
        .unwrap();
    deps.disk_budget = disk.clone();
    let deps = Arc::new(deps);

    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();
    let build = tokio::spawn(run_project_build(
        "w".into(),
        1,
        tar_gz(&data.join("src")),
        false,
        deps,
        lock,
    ));
    let workspace = data.join("builds/w/1");
    // Queued for its VM: the job's own small growths are admitted at once, so a waiter that
    // stays queued (once its build input exists) is the target's VM.
    let input_made = || {
        std::fs::read_dir(&workspace)
            .map(|d| {
                d.flatten()
                    .any(|e| e.file_name().to_string_lossy().ends_with(".input"))
            })
            .unwrap_or(false)
    };
    while !(disk.queued() >= 1 && input_made()) {
        assert!(!build.is_finished(), "{:?}", build.await);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let images: Vec<_> = std::fs::read_dir(&workspace)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".img"))
        .collect();
    assert!(
        images.is_empty(),
        "a queued target wrote {images:?} before it was admitted"
    );
    // Cancelled while queued: it leaves the queue and holds nothing.
    build.abort();
    let _ = build.await;
    assert_eq!((disk.queued(), disk.held()), (0, 95 * GIB));
    drop(other);
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test]
async fn admission_hands_a_seal_captured_cache_its_capture_room() {
    let data = scratch_dir("jkb-capture-room");
    let store = one_server_project(&data, "c");
    let mut deps = host_only_build_deps(
        &data,
        store,
        BuildNetwork::Offline,
        crate::build_mem_budget::BuildMemBudget::unlimited(),
    );
    // 50 GiB free, 20 reserved: 30 GiB of headroom for a capture.
    deps.disk_budget = Arc::new(BuildDiskBudget::new(
        Arc::new(FixedProbe(Ok(DiskSample {
            free_bytes: 50 * GIB,
            reserve_bytes: 20 * GIB,
        }))),
        Duration::from_secs(5),
    ));
    let cache = data.join("rust.img");
    std::fs::File::create(&cache)
        .unwrap()
        .set_len(3 * GIB)
        .unwrap();
    let drives = |seal_captured| Drives {
        scratch_bytes: GIB,
        output_bytes: GIB,
        source_bytes: GIB,
        console_log_bytes: 0,
        cache: Some(&cache),
        seal_captured,
    };

    let a = admit(&deps, "c", "api", Group::fresh(), &drives(true))
        .await
        .unwrap();
    let room = a
        .capture_room
        .as_ref()
        .expect("a seal-captured cache gets a capture room");
    assert_eq!(room.allowance_bytes, 3 * GIB, "the image's own length");
    assert_eq!(room.allowance_bytes, a.need.capture_allowance);
    assert_eq!(
        (room.headroom)().unwrap(),
        30 * GIB,
        "read from the disk budget"
    );
    assert_eq!(a.disk.units(), a.need.total);
    drop(a);

    let live = admit(&deps, "c", "api", Group::fresh(), &drives(false))
        .await
        .unwrap();
    assert!(
        live.capture_room.is_none(),
        "a live-persisted cache is never copied"
    );
    drop(live);
    let _ = std::fs::remove_dir_all(&data);
}
