//! What sealed a two-phase build's network, as the host sees it (`BuildRun::seal`, which the
//! orchestrator hands to `outcome::failure` as `VmEnd::seal`). The orchestrator doesn't keep it
//! past its verdict, so these drive `BuildVm` directly, configured as `vm_build` configures a
//! two-phase Dockerfile target (dockerfile toolchain, public-any lease, `fetch_stage`).

use super::df_harness::dockerfile_net;
use super::*;
use jkbase_orch::build_output;
use jkbase_orch::build_vm::{BuildOutcome, BuildRun, BuildVm, BuildVmConfig, SealCause};

/// Run one two-phase Dockerfile build VM over `dockerfile` (fetch stage `deps`) with network
/// window `fetch_deadline`. Returns the run, the guest's exit status and its build log.
async fn two_phase_vm(
    tag: &str,
    dockerfile: &str,
    fetch_deadline: Duration,
) -> Option<(BuildRun, Option<i32>, String)> {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return None;
    };
    let Ok(fc_release) = std::env::var("JKB_FC_RELEASE").map(PathBuf::from) else {
        eprintln!("skip: set JKB_FC_RELEASE");
        return None;
    };
    let toolchain = data.join("toolchains").join("dockerfile.ext4");
    if !toolchain.exists() {
        eprintln!("skip: {} not baked", toolchain.display());
        return None;
    }
    let net = dockerfile_net().await?;

    let src = data.join(format!("{tag}-src"));
    let _ = std::fs::remove_dir_all(&src);
    write(src.join("Dockerfile"), dockerfile);
    let workspace = data.join(format!("{tag}-ws"));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).unwrap();
    let (source_img, output_img) = (workspace.join("source.img"), workspace.join("output.img"));
    build_ro_ext4_from_dir(
        &src,
        &source_img,
        16,
        jkbase_orch::host_io::IoClass::unplaced_build(),
    )
    .unwrap();
    let chroot_base = data.join(format!("bj-{tag}"));
    std::fs::create_dir_all(&chroot_base).unwrap();

    // A Dockerfile lease: its guest IP is granted the public-any proxy (Docker Hub).
    let lease = net.acquire(true).await.expect("acquire build net");
    let (tap, mac, ip) = (lease.tap.clone(), lease.mac.clone(), lease.guest_ip.clone());
    let lease = SharedLease::new(lease);
    let (scratch, out) = (4u64 << 30, 256u64 << 20);
    let cfg = BuildVmConfig {
        jailer_bin: fc_release.join("jailer-v1.15.1-x86_64"),
        firecracker_bin: fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: fixture_kernel(&data),
        toolchain_rootfs: toolchain,
        source_drive: source_img,
        scratch_size_bytes: scratch,
        output_drive: output_img.clone(),
        output_size_bytes: out,
        cache_drive: None,
        persist_cache_from_seal: false,
        compile_cache: None,
        cache_capture_room: None,
        host_io: jkbase_orch::host_io::BuildIo::unplaced(),
        vcpu_count: 2,
        mem_size_mib: 2048,
        vsock_cid: None,
        timeout: Duration::from_secs(600),
        chroot_base,
        cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
        uid: 100_000,
        gid: 100_000,
        parent_cgroup: "jkbase-build".into(),
        cgroup_pids_max: 1024,
        cgroup_mem_max_bytes: 2560 << 20,
        cgroup_cpu_max: "200000 100000".into(),
        fsize_limit_bytes: Some(scratch.max(out)),
        console_log_max_bytes: 1024 * 1024,
        seccomp_filter: None,
        netns: None,
        tap_device: Some(tap),
        guest_mac: Some(mac),
        guest_ip: Some(ip),
        gateway_ip: Some(net.gateway.clone()),
        egress_proxy: Some(net.proxy_url_for(true)),
        lang_hint: None,
        export_layered: true,
        build_function: false,
        build_static: false,
        builder_hint: crate::build_orchestrator::dockerfile::builder_hint(true),
        dockerfile: Some("Dockerfile".into()),
        fetch_stage: Some("deps".into()),
        build_subdir: Some(".".into()),
        fetch_deadline,
        seal: Some(lease.seal()),
    };
    let run = BuildVm::run(tag, &cfg, &workspace.join("run")).await;
    let released_at_seal = lease.is_released();
    lease.release().await;
    let run = run.expect("build VM run");
    assert!(
        released_at_seal,
        "{tag}: the seal must return the network lease"
    );
    let status =
        build_output::read_status(&output_img, jkbase_orch::host_io::IoClass::unplaced_build())
            .ok()
            .flatten();
    let log = build_output::read_capped(
        &output_img,
        "/build.log",
        16 * 1024,
        jkbase_orch::host_io::IoClass::unplaced_build(),
    )
    .ok()
    .flatten()
    .map(|b| String::from_utf8_lossy(&b).into_owned())
    .unwrap_or_default();
    println!(
        "--- {tag}: {:?} seal={:?} wall={:?} status={status:?}\n{log}",
        run.outcome, run.seal, run.wall
    );
    let _ = std::fs::remove_dir_all(&workspace);
    Some((run, status, log))
}

/// A two-phase build that finishes phase 1 inside the window is sealed by the guest's
/// fetch-complete marker (`SealCause::Signalled`), not the deadline, and builds; one whose
/// phase 1 is still running at the window's end is sealed by the deadline
/// (`SealCause::Deadline`), which the orchestrator turns into the window failure
/// (`two_phase::two_phase_phase_1_past_the_window_fails_with_the_window_message`). The second
/// half shows the first assertion can fail.
#[tokio::test]
#[ignore = "two-phase dockerfile: KVM + root + dockerfile.ext4 + internet + `sudo tools/dev net`"]
async fn two_phase_seal_cause_reaches_the_host() {
    let in_time = "FROM alpine:3.20 AS deps\nRUN echo fetched > /fetched\n\n\
                   FROM deps\nRUN cat /fetched\nCMD [\"true\"]\n";
    let Some((run, status, log)) = two_phase_vm("tpseal", in_time, Duration::from_secs(300)).await
    else {
        return;
    };
    assert_eq!(
        run.outcome,
        BuildOutcome::Completed,
        "the VM completes:\n{log}"
    );
    assert_eq!(status, Some(0), "the build succeeds:\n{log}");
    assert_eq!(
        run.seal,
        Some(SealCause::Signalled),
        "phase 1 finished in time, so the guest's marker sealed the network"
    );
    assert!(
        run.wall < Duration::from_secs(300),
        "the build ended before the window would have: {:?}",
        run.wall
    );

    let overrun = "FROM alpine:3.20 AS deps\nRUN sleep 120\n\nFROM deps\nCMD [\"true\"]\n";
    let (run, status, log) = two_phase_vm("tpsealdl", overrun, Duration::from_secs(30))
        .await
        .expect("the box ran the first build");
    assert_eq!(
        run.seal,
        Some(SealCause::Deadline),
        "the window sealed it:\n{log}"
    );
    assert_ne!(
        status,
        Some(0),
        "the guest fails a phase 1 the window cut off:\n{log}"
    );
    assert!(
        log.contains("fetch stage `deps` exceeded the 30 s network window"),
        "the guest's own window message: {log}"
    );
    println!("PASS: in-time two-phase build sealed by the guest's marker; overrun by the deadline");
}
