//! Build-disk admission: what a build VM needs, a job's one admission sized from its upload
//! (and refused before it writes anything when it can never fit, or waiting holding nothing),
//! a VM checked against its slot, and the capture bound handed to the VM.

use super::*;
use crate::build_disk_budget::{BuildDiskBudget, DiskSample, FixedProbe};
use crate::build_orchestrator::admission::{DiskNeed, Drives, admit, disk_need};
use crate::build_orchestrator::job_need::{
    JobNeed, Planned, SOURCE_IMAGE_HEADROOM_MIB, fixed, job_need,
};
use crate::build_orchestrator::workspace::{BLOCK, file_cost, unpack};
use crate::fair_admission::Want;

const GIB: u64 = 1 << 30;

#[test]
fn a_vm_needs_every_drive_its_source_image_and_its_capture_allowance() {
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
    };
    // Captured at the seal: the cache counts twice (live image + its copy). 16 scratch + 6
    // output + 1 source + 4 cache + 4 capture. (Collection is the job's: `job_need`.)
    assert_eq!(
        disk_need(&drives(Some(cache), true), 4 * GIB).unwrap(),
        need(31 * GIB, 4 * GIB)
    );
    // Live-persisted cache: renamed, never copied.
    assert_eq!(
        disk_need(&drives(Some(cache), false), 4 * GIB).unwrap(),
        need(27 * GIB, 0)
    );
    // No cache attached: nothing to capture.
    assert_eq!(
        disk_need(&drives(None, true), 0).unwrap(),
        need(23 * GIB, 0)
    );
    // Overflow refuses rather than wrapping to a small reservation.
    assert!(disk_need(&drives(Some(cache), true), u64::MAX / 2).is_err());
}

/// A deploy whose files and one build VM can never fit is refused at once, before it writes
/// anything (or takes memory), with a message that leaks no host detail.
#[tokio::test]
async fn a_deploy_that_can_never_fit_is_refused_before_it_writes_anything() {
    let data = scratch_dir("jkb-disk-refused");
    let store = one_server_project(&data, "df");
    // A memory budget nothing fits: reaching it would fail with ITS error, so the disk message
    // below proves disk was refused first.
    let mem = crate::build_mem_budget::BuildMemBudget::new(0, Duration::from_secs(1));
    let mut deps = host_only_build_deps(&data, store, BuildNetwork::Offline, mem);
    deps.scratch_size_bytes = 4 * GIB;
    deps.output_size_bytes = GIB;
    // 3 GiB of room (8 free, 5 reserved): a deploy with a 5 GiB VM never fits.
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
        BuildOptions::default(),
        Arc::clone(&deps),
        lock,
    )
    .await
    .expect_err("a deploy bigger than the host disk must be refused");
    let err = format!("{err:#}");
    // 4 scratch + 1 output + the 17 MiB source image, and 1 collected output.
    assert!(
        err.contains("this deploy needs 6.0 GiB of build disk"),
        "{err}"
    );
    assert!(!data.join("builds/df").exists(), "nothing was written");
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

/// A deploy that must wait for build disk waits at intake, before its first write, holding
/// nothing: cancelled there, it leaves the queue and the budget as they were.
#[tokio::test]
async fn a_deploy_waiting_for_build_disk_has_written_nothing() {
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
    // 100 GiB of room, 95 of it held by another tenant: this deploy's ~6 GiB waits.
    let disk = Arc::new(BuildDiskBudget::new(
        Arc::new(FixedProbe(Ok(DiskSample {
            free_bytes: 100 * GIB,
            reserve_bytes: 0,
        }))),
        Duration::from_secs(3600),
    ));
    let other = disk
        .reserve("tenant:other", Want::exact(95 * GIB))
        .await
        .unwrap();
    deps.disk_budget = disk.clone();
    let deps = Arc::new(deps);

    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();
    let build = tokio::spawn(run_project_build(
        "w".into(),
        1,
        tar_gz(&data.join("src")),
        BuildOptions::default(),
        deps,
        lock,
    ));
    while disk.queued() == 0 {
        assert!(!build.is_finished(), "{:?}", build.await);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        !data.join("builds/w").exists(),
        "a queued deploy wrote nothing"
    );
    assert_eq!(disk.held(), 95 * GIB, "and holds nothing");
    // Cancelled while queued: it leaves the queue.
    build.abort();
    let _ = build.await;
    assert_eq!((disk.queued(), disk.held()), (0, 95 * GIB));
    drop(other);
    let _ = std::fs::remove_dir_all(&data);
}

/// The job's worst case from its upload: its files (the exact unpack, a link pass per target
/// and committed site, sidecars, its own directories, an output drive per target) and one
/// VM's slot (drives, source image, cache twice, console log); at most `max_concurrent` VMs,
/// scaled down to what a grant covers.
#[test]
fn a_jobs_need_is_its_files_and_a_slot_per_vm_it_may_run() {
    let data = scratch_dir("jkb-job-need");
    let src = data.join("src");
    for (rel, body) in [
        (
            "jkbase.toml",
            "[project]\nname = \"n\"\n[servers.a]\nsource = \"a\"\nport = 1\n\
                         [servers.b]\nsource = \"b\"\nport = 2\n[servers.c]\nsource = \"c\"\nport = 3\n",
        ),
        ("a/x.js", "a"),
        ("b/x.js", "b"),
        ("c/x.js", "c"),
    ] {
        std::fs::create_dir_all(src.join(rel).parent().unwrap()).unwrap();
        std::fs::write(src.join(rel), body).unwrap();
    }
    let store = jkbase_control::store::Store::open(&data.join("t.redb")).unwrap();
    let mut deps = host_only_build_deps(
        &data,
        store,
        BuildNetwork::Offline,
        crate::build_mem_budget::BuildMemBudget::unlimited(),
    );
    (deps.scratch_size_bytes, deps.output_size_bytes) = (4 * GIB, GIB);
    (
        deps.cache_size_bytes,
        deps.console_log_max_bytes,
        deps.max_concurrent,
    ) = (2 * GIB, 1 << 20, 2);
    let survey = unpack::survey(&tar_gz(&src)[..], u64::MAX, "t").unwrap();
    let config = ProjectConfig::load(&src.join("jkbase.toml")).unwrap();
    let specs = enumerate_targets(&config);
    let sidecars = crate::build_orchestrator::assemble::render_sidecars(&config).unwrap();
    let need = job_need(
        &deps,
        &Planned {
            survey: &survey,
            config: &config,
            specs: &specs,
            sidecars: &sidecars,
        },
    )
    .unwrap();

    let sidecar_bytes: u64 = sidecars
        .iter()
        .map(|(_, b)| file_cost(b.len() as u64))
        .sum();
    let files = survey.unpack + 3 * (survey.link + 2 * BLOCK) + sidecar_bytes + fixed() + 3 * GIB;
    let source = jkbase_orch::build_image::ro_ext4_size_for_kib(
        survey.content.div_ceil(1024),
        SOURCE_IMAGE_HEADROOM_MIB,
    )
    .unwrap();
    let per_vm = 4 * GIB + GIB + source + 2 * (2 * GIB) + (1 << 20) + 2 * BLOCK;
    assert_eq!(
        need,
        JobNeed {
            files,
            per_vm,
            max_vms: 2,
            pass: survey.link + 2 * BLOCK,
            targets_files: 3 * (survey.link + 2 * BLOCK) + 3 * GIB,
        },
        "three targets, two at once; all of the files but intake's are the targets'"
    );
    let want = need.want();
    assert_eq!(
        (want.min, want.step, want.extra),
        (files + per_vm, per_vm, 1)
    );
    assert_eq!(need.vms_in(files + per_vm), 1, "scaled down to one VM");
    assert_eq!(need.vms_in(files + 2 * per_vm), 2);
    let none = JobNeed { max_vms: 0, ..need };
    assert_eq!(none.want().min, files, "no targets: its files alone");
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

    let a = admit(&deps, "c", "api", u64::MAX, &drives(true))
        .await
        .unwrap();
    let room = a
        .capture_room
        .as_ref()
        .expect("a seal-captured cache gets a capture room");
    assert_eq!(room.allowance_bytes, 3 * GIB, "the image's own length");
    assert_eq!(
        room.allowance_bytes,
        disk_need(&drives(true), 3 * GIB).unwrap().capture_allowance
    );
    assert_eq!(
        (room.headroom)().unwrap(),
        30 * GIB,
        "read from the disk budget"
    );
    drop(a);

    // A VM past its job's slot fails at once; it never waits for more.
    let need = disk_need(&drives(true), 3 * GIB).unwrap().total;
    let err = admit(&deps, "c", "api", need - 1, &drives(true))
        .await
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("more than the"), "{err:#}");

    let live = admit(&deps, "c", "api", u64::MAX, &drives(false))
        .await
        .unwrap();
    assert!(
        live.capture_room.is_none(),
        "a live-persisted cache is never copied"
    );
    drop(live);
    let _ = std::fs::remove_dir_all(&data);
}

/// A Dockerfile target's slot covers the 16 GiB layer cache it attaches, captured at the seal:
/// exactly what `admit` will check that VM's need against — never the (smaller) configured
/// warm-cache size, or every Dockerfile build with a cache would fail against its own slot.
#[test]
fn a_dockerfile_targets_slot_covers_its_layer_cache_and_capture() {
    use crate::build_orchestrator::warm_cache::layer::DOCKERFILE_CACHE_BYTES;
    let data = scratch_dir("jkb-job-need-df");
    let src = data.join("src");
    for (rel, body) in [
        (
            "jkbase.toml",
            "[project]\nname = \"n\"\n[servers.api]\nbuilder = \"dockerfile\"\n\
             dockerfile = \"./api/Dockerfile\"\nport = 3000\n",
        ),
        ("api/Dockerfile", "FROM scratch\n"),
    ] {
        std::fs::create_dir_all(src.join(rel).parent().unwrap()).unwrap();
        std::fs::write(src.join(rel), body).unwrap();
    }
    let store = jkbase_control::store::Store::open(&data.join("t.redb")).unwrap();
    let mut deps = host_only_build_deps(
        &data,
        store,
        BuildNetwork::Offline,
        crate::build_mem_budget::BuildMemBudget::unlimited(),
    );
    (deps.cache_size_bytes, deps.console_log_max_bytes) = (2 * GIB, 1 << 20);
    let survey = unpack::survey(&tar_gz(&src)[..], u64::MAX, "t").unwrap();
    let config = ProjectConfig::load(&src.join("jkbase.toml")).unwrap();
    let specs = enumerate_targets(&config);
    let sidecars = crate::build_orchestrator::assemble::render_sidecars(&config).unwrap();
    let need = job_need(
        &deps,
        &Planned {
            survey: &survey,
            config: &config,
            specs: &specs,
            sidecars: &sidecars,
        },
    )
    .unwrap();

    let (scratch, output) = crate::build_orchestrator::dockerfile::drive_sizes(&deps, true);
    let source = jkbase_orch::build_image::ro_ext4_size_for_kib(
        survey.content.div_ceil(1024),
        SOURCE_IMAGE_HEADROOM_MIB,
    )
    .unwrap();
    // What `admit` computes for this VM once its layer cache (seal-captured: the dockerfile
    // toolchain always is) is attached at its full logical size.
    let attached = disk_need(
        &Drives {
            scratch_bytes: scratch,
            output_bytes: output,
            source_bytes: source,
            cache: Some(Path::new("df-api.sealcap.img")),
            seal_captured: true,
            console_log_bytes: deps.console_log_max_bytes,
        },
        DOCKERFILE_CACHE_BYTES,
    )
    .unwrap();
    assert_eq!(
        need.per_vm, attached.total,
        "the slot is the VM's need with its layer cache"
    );
    assert_eq!(
        need.per_vm,
        scratch + output + source + 2 * DOCKERFILE_CACHE_BYTES + (1 << 20) + 2 * BLOCK
    );
    let _ = std::fs::remove_dir_all(&data);
}
