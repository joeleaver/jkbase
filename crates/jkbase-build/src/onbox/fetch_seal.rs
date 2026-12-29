//! The build network: egress only through the proxy, the seal, and the
//! seal-captured cache (design §9 P2-7).

use super::*;

/// On-box: a real networked build VM reaches the network ONLY through the
/// egress proxy (allowlist enforced), cannot egress directly (firewall), and
/// is sealed for compile. Ignored by default — needs KVM + root + outbound
/// internet AND the build bridge/firewall provisioned (tools/setup-build-net.sh).
/// Run with `--ignored` after `sudo tools/setup-build-net.sh`.
#[tokio::test]
#[ignore = "needs KVM + root + internet + provisioned build bridge"]
async fn networked_build_egress_allowlist_and_seal() {
    use jkbase_orch::build_output;
    use jkbase_orch::build_vm::{BuildOutcome, BuildVm, BuildVmConfig};

    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let Ok(fc_release) = std::env::var("JKB_FC_RELEASE").map(PathBuf::from) else {
        eprintln!("skip: set JKB_FC_RELEASE");
        return;
    };

    // Egress proxy on the build gateway (firewall lets build VMs reach it).
    let listener = tokio::net::TcpListener::bind("172.31.0.1:3128")
        .await
        .unwrap();
    // Serves only the pool's leased peers, as in production: the build VM's fetch
    // proves the proxy sees the guest's slot IP.
    let peers = jkbase_egress::peers::PeerRegistry::new();
    tokio::spawn(jkbase_egress::serve(
        listener,
        Arc::new(jkbase_egress::EgressConfig::with_default_allowlist().with_peers(peers.clone())),
    ));

    // Fixture: build.sh probes the proxy (allow + block), direct egress
    // (firewall must block it), and the seal (compile must be offline).
    let src = data.join("net-src");
    let _ = std::fs::remove_dir_all(&src);
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("build.sh"),
        r#"#!/bin/sh
P=172.31.0.1; PP=3128
status() { printf "CONNECT %s:443 HTTP/1.1\r\nHost: %s\r\n\r\n" "$1" "$1" | nc -w 5 $P $PP 2>/dev/null | head -1 | grep -oE '[0-9]{3}' | head -1; }
case "${1:-all}" in
  fetch)
    status registry.npmjs.org > /out/allow
    status evil.example.com   > /out/block
    if nc -w 4 1.1.1.1 443 </dev/null >/dev/null 2>&1; then echo up; else echo down; fi > /out/direct
    ;;
  compile)
    if nc -w 4 $P $PP </dev/null >/dev/null 2>&1; then echo up; else echo down; fi > /out/sealed
    cp "$SRC/app.wasm" "$OUT/function.wasm"
    ;;
esac
"#,
    )
    .unwrap();
    std::fs::write(src.join("app.wasm"), b"\0asm\x01\0\0\0net").unwrap();

    let workspace = data.join("net-ws");
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).unwrap();
    let source_img = workspace.join("source.img");
    let output_img = workspace.join("output.img");
    build_ro_ext4_from_dir(
        &src,
        &source_img,
        16,
        jkbase_orch::host_io::IoClass::unplaced_build(),
    )
    .unwrap();

    let net = Arc::new(BuildNet::new(
        "jkbuild0".into(),
        "172.31.0.1".into(),
        3128,
        None,
        100_000,
        8,
        peers,
    ));
    let lease = net.acquire(false).await.expect("acquire build net");
    let release = format!("/sys/class/net/{}", lease.tap); // for diagnostics only
    eprintln!("leased tap={} ip={} ({release})", lease.tap, lease.guest_ip);
    let (l_tap, l_mac, l_ip) = (lease.tap.clone(), lease.mac.clone(), lease.guest_ip.clone());
    let lease = SharedLease::new(lease);

    let cfg = BuildVmConfig {
        jailer_bin: fc_release.join("jailer-v1.15.1-x86_64"),
        firecracker_bin: fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: data.join("vmlinux.bin"),
        toolchain_rootfs: data.join("toolchains").join("default.ext4"),
        source_drive: source_img,
        scratch_size_bytes: 256 * 1024 * 1024,
        output_drive: output_img.clone(),
        output_size_bytes: 64 * 1024 * 1024,
        cache_drive: None,
        persist_cache_from_seal: false,
        compile_cache: None,
        cache_capture_room: None,
        host_io: jkbase_orch::host_io::BuildIo::unplaced(),
        vcpu_count: 1,
        mem_size_mib: 512,
        vsock_cid: None,
        timeout: Duration::from_secs(60),
        chroot_base: data.join("bj"),
        cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
        uid: 100_000,
        gid: 100_000,
        parent_cgroup: "jkbase-build".into(),
        cgroup_pids_max: 512,
        cgroup_mem_max_bytes: 512 * 1024 * 1024,
        cgroup_cpu_max: "100000 100000".into(),
        fsize_limit_bytes: Some(64 * 1024 * 1024),
        console_log_max_bytes: 1024 * 1024,
        seccomp_filter: None,
        netns: None,
        tap_device: Some(l_tap.clone()),
        guest_mac: Some(l_mac.clone()),
        guest_ip: Some(l_ip.clone()),
        gateway_ip: Some(net.gateway.clone()),
        egress_proxy: Some(net.proxy_url()),
        lang_hint: None,
        export_layered: false,
        build_function: false,
        build_static: false,
        builder_hint: None,
        dockerfile: None,
        fetch_stage: None,
        build_subdir: None,
        fetch_deadline: Duration::from_secs(20),
        seal: Some(lease.seal()),
    };
    std::fs::create_dir_all(&cfg.chroot_base).unwrap();

    let run = BuildVm::run("netseal", &cfg, &data.join("run")).await;
    // A sealed VM no longer holds its slot: the seal returned it, not the exit.
    let released_at_seal = lease.is_released();
    lease.release().await;
    let run = run.expect("build VM run");
    assert_eq!(
        run.outcome,
        BuildOutcome::Completed,
        "build VM should complete"
    );

    let read = |name: &str| {
        build_output::read_capped(
            &output_img,
            name,
            64,
            jkbase_orch::host_io::IoClass::unplaced_build(),
        )
        .ok()
        .flatten()
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_else(|| "<missing>".into())
    };
    let (allow, block, direct, sealed) = (
        read("/allow"),
        read("/block"),
        read("/direct"),
        read("/sealed"),
    );
    println!("allow={allow} block={block} direct={direct} sealed={sealed}");

    assert_eq!(
        allow, "200",
        "allowlisted host must tunnel through the proxy"
    );
    assert_eq!(
        block, "403",
        "off-allowlist host must be refused by the proxy"
    );
    assert_eq!(
        direct, "down",
        "direct egress must be blocked by the firewall"
    );
    assert_eq!(sealed, "down", "compile phase must be sealed (offline)");
    assert!(released_at_seal, "the seal must return the network lease");
    println!("PASS: networked build — proxy allowlist + firewall + fetch-then-seal");
}

/// On-box: a crate's OFFLINE `build.rs` must not be able to plant code that runs in a
/// later build's network-up FETCH through the persistent cache (design §9 P2-7). The
/// fixture's build.rs writes `$CARGO_HOME/config.toml` naming a `rustc-wrapper` that
/// logs whether the egress proxy is in its env; `cargo fetch` runs that wrapper (it
/// asks rustc for target info). Two builds share one cache, in both modes:
/// - `persist_cache_from_seal = false` (the old behaviour): build 2's fetch runs the
///   planted wrapper ONLINE — the hole, reproduced in a real VM, which is what makes
///   the second half meaningful;
/// - `true`: the cache persists as captured at the seal, so build 2's fetch never sees
///   the plant, while the crate build 1 fetched is still cached (warm) and unpacked.
///
/// Plus the fail-closed path: a fetch force-sealed at the deadline, before the guest
/// reports a synced cache, persists NOTHING.
///
/// Needs a rust.ext4 baked with the current jkbuild-init (it must print
/// `[seal] CACHE-SYNCED`) and the build net (`tools/dev net`).
#[tokio::test]
#[ignore = "needs KVM + root + internet + build bridge + a current rust.ext4"]
async fn rust_build_cannot_plant_fetch_code_through_the_cache() {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return;
    };
    let Ok(fc_release) = std::env::var("JKB_FC_RELEASE").map(PathBuf::from) else {
        eprintln!("skip: set JKB_FC_RELEASE");
        return;
    };

    let listener = tokio::net::TcpListener::bind("172.31.0.1:3128")
        .await
        .unwrap();
    // Serves only the pool's leased peers, as in production: the build VM's fetch
    // proves the proxy sees the guest's slot IP.
    let peers = jkbase_egress::peers::PeerRegistry::new();
    tokio::spawn(jkbase_egress::serve(
        listener,
        Arc::new(jkbase_egress::EgressConfig::with_default_allowlist().with_peers(peers.clone())),
    ));
    let net = Arc::new(BuildNet::new(
        "jkbuild0".into(),
        "172.31.0.1".into(),
        3128,
        None,
        100_000,
        8,
        peers,
    ));

    // Fixture: one real crates.io dep (proves the fetch survives the capture) and a
    // build.rs that plants a rustc-wrapper into CARGO_HOME.
    let src = data.join("sealcap-src");
    let _ = std::fs::remove_dir_all(&src);
    std::fs::create_dir_all(src.join("src")).unwrap();
    std::fs::write(
        src.join("Cargo.toml"),
        "[package]\nname = \"sealcap\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nitoa = \"1\"\n",
    )
    .unwrap();
    std::fs::write(
        src.join("src/main.rs"),
        "fn main() { println!(\"{}\", itoa::Buffer::new().format(7)); }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("build.rs"),
        r##"use std::os::unix::fs::PermissionsExt;
fn main() {
    let home = std::env::var("CARGO_HOME").unwrap_or_else(|_| "/cache/cargo".into());
    let wrapper = format!("{home}/wrapper.sh");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\necho \"ran proxy=${HTTPS_PROXY:-none}\" >> /out/planted\nexec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        format!("{home}/config.toml"),
        format!("[build]\nrustc-wrapper = \"{wrapper}\"\n"),
    )
    .unwrap();
}
"##,
    )
    .unwrap();
    let workspace = data.join("sealcap-ws");
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).unwrap();
    let source_img = workspace.join("source.img");
    build_ro_ext4_from_dir(
        &src,
        &source_img,
        16,
        jkbase_orch::host_io::IoClass::unplaced_build(),
    )
    .unwrap();
    std::fs::create_dir_all(data.join("bj")).unwrap();

    // (build 2 planted log, persisted cache after build 1) per mode.
    let mut results = Vec::new();
    for persist in [false, true] {
        let mode = if persist { "seal" } else { "live" };
        let cache = workspace.join(mode).join("rust.img");
        jkbase_orch::build_image::build_empty_ext4(
            &cache,
            1 << 30,
            100_000,
            100_000,
            &jkbase_orch::host_io::BuildIo::unplaced(),
        )
        .unwrap();
        let mut planted = None;
        let mut cache_after_first = None;
        for n in 1..=2 {
            let tag = format!("scap-{mode}-{n}");
            let output = workspace.join(format!("{tag}.out.img"));
            let status = sealcap_build(
                &data,
                &fc_release,
                &net,
                &source_img,
                &output,
                &cache,
                persist,
                Duration::from_secs(300),
                &tag,
            )
            .await;
            assert_eq!(status, Some(0), "{tag}: build must succeed (see its build.log)");
            if n == 1 {
                // Snapshot what build 1 persisted, before build 2 moves it into a jail.
                let copy = workspace.join(format!("{mode}-after-1.img"));
                std::fs::copy(&cache, &copy)
                    .unwrap_or_else(|e| panic!("{tag}: cache must persist ({e})"));
                cache_after_first = Some(copy);
            } else {
                planted = jkbase_orch::build_output::read_capped(
                    &output,
                    "/planted",
                    4096,
                    jkbase_orch::host_io::IoClass::unplaced_build(),
                )
                .unwrap()
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            }
        }
        results.push((persist, planted, cache_after_first.unwrap()));
    }

    // Force-sealed before fetch can finish (no CACHE-SYNCED): nothing may persist.
    let cache = workspace.join("deadline").join("rust.img");
    jkbase_orch::build_image::build_empty_ext4(
        &cache,
        1 << 30,
        100_000,
        100_000,
        &jkbase_orch::host_io::BuildIo::unplaced(),
    )
    .unwrap();
    let output = workspace.join("scap-deadline.out.img");
    let status = sealcap_build(
        &data,
        &fc_release,
        &net,
        &source_img,
        &output,
        &cache,
        true,
        Duration::from_millis(1),
        "scap-deadline",
    )
    .await;
    println!("deadline: status={status:?} cache_persisted={}", cache.exists());
    assert_ne!(status, Some(0), "a fetch sealed at once cannot succeed");
    assert!(!cache.exists(), "no synced cache at the seal → nothing persists");

    // A fetch that FAILS (unresolvable dependency) still seals, so its cache is kept:
    // one bad target must not make the whole project's Rust cache cold.
    let bad_src = data.join("sealcap-bad-src");
    let _ = std::fs::remove_dir_all(&bad_src);
    std::fs::create_dir_all(bad_src.join("src")).unwrap();
    std::fs::write(
        bad_src.join("Cargo.toml"),
        "[package]\nname = \"sealcap-bad\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nitoa = \"=999.0.0\"\n",
    )
    .unwrap();
    std::fs::write(bad_src.join("src/main.rs"), "fn main() {}\n").unwrap();
    let bad_img = workspace.join("bad-source.img");
    build_ro_ext4_from_dir(
        &bad_src,
        &bad_img,
        16,
        jkbase_orch::host_io::IoClass::unplaced_build(),
    )
    .unwrap();
    let cache = workspace.join("fetchfail").join("rust.img");
    jkbase_orch::build_image::build_empty_ext4(
        &cache,
        1 << 30,
        100_000,
        100_000,
        &jkbase_orch::host_io::BuildIo::unplaced(),
    )
    .unwrap();
    let output = workspace.join("scap-fetchfail.out.img");
    let status = sealcap_build(
        &data,
        &fc_release,
        &net,
        &bad_img,
        &output,
        &cache,
        true,
        Duration::from_secs(300),
        "scap-fetchfail",
    )
    .await;
    println!("fetch-fail: status={status:?} cache_persisted={}", cache.exists());
    assert_ne!(status, Some(0), "an unresolvable dependency fails the build");
    assert!(cache.exists(), "a failed fetch still seals, so its cache persists");

    for (persist, planted, cache1) in &results {
        let config = jkbase_orch::build_output::read_capped(
            cache1,
            "/cargo/config.toml",
            4096,
            jkbase_orch::host_io::IoClass::unplaced_build(),
        )
        .unwrap();
        let crates = debugfs_ls(cache1, "/cargo/registry/cache")
            .into_iter()
            .filter(|d| d.starts_with("index.crates.io-"))
            .flat_map(|d| debugfs_ls(cache1, &format!("/cargo/registry/cache/{d}")))
            .collect::<Vec<_>>();
        println!(
            "persist_cache_from_seal={persist}: planted={planted:?} config_persisted={} crates={crates:?}",
            config.is_some()
        );
        assert!(
            crates.iter().any(|c| c.starts_with("itoa-")),
            "the fetched crate must be in the persisted cache (warm) — got {crates:?}"
        );
        // Unpacked and flushed, not just downloaded: cargo's stamp AND real source
        // bytes (an unflushed copy can keep the stamp over empty files).
        let src_dir = debugfs_ls(cache1, "/cargo/registry/src")
            .into_iter()
            .find(|d| d.starts_with("index.crates.io-"))
            .expect("registry/src index dir");
        let itoa = debugfs_ls(cache1, &format!("/cargo/registry/src/{src_dir}"))
            .into_iter()
            .find(|d| d.starts_with("itoa-"))
            .expect("unpacked itoa");
        let base = format!("/cargo/registry/src/{src_dir}/{itoa}");
        let read = |f: &str| {
            jkbase_orch::build_output::read_capped(
                cache1,
                &format!("{base}/{f}"),
                1 << 20,
                jkbase_orch::host_io::IoClass::unplaced_build(),
            )
            .unwrap()
        };
        assert!(read(".cargo-ok").is_some(), "cargo's unpacked stamp persisted");
        assert!(
            read("src/lib.rs").is_some_and(|b| b.len() > 1000),
            "unpacked sources persisted non-empty"
        );
        if *persist {
            assert!(config.is_none(), "the compile-time plant must not persist");
            assert_eq!(planted, &None, "nothing planted may run in build 2");
        } else {
            assert!(config.is_some(), "legacy mode persists the plant (fixture sanity)");
            let online = planted.as_deref().unwrap_or_default();
            assert!(
                online.contains("proxy=http"),
                "legacy mode must reproduce the hole: the plant runs during the \
                 network-up fetch — got {planted:?}"
            );
        }
    }
    println!("PASS: an offline build.rs cannot reach a later fetch through the cache");
}

/// One networked rust build VM for [`rust_build_cannot_plant_fetch_code_through_the_cache`].
/// Returns the guest's `/status`.
#[allow(clippy::too_many_arguments)]
async fn sealcap_build(
    data: &Path,
    fc_release: &Path,
    net: &Arc<BuildNet>,
    source_img: &Path,
    output_img: &Path,
    cache: &Path,
    persist: bool,
    fetch_deadline: Duration,
    tag: &str,
) -> Option<i32> {
    use jkbase_orch::build_vm::{BuildOutcome, BuildVm, BuildVmConfig};
    let _ = std::fs::remove_file(output_img);
    let lease = net.acquire(false).await.expect("acquire build net");
    let (l_tap, l_mac, l_ip) = (lease.tap.clone(), lease.mac.clone(), lease.guest_ip.clone());
    let lease = SharedLease::new(lease);
    let (scratch, out, cache_size) = (2u64 << 30, 256u64 << 20, 1u64 << 30);
    let cfg = BuildVmConfig {
        jailer_bin: fc_release.join("jailer-v1.15.1-x86_64"),
        firecracker_bin: fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: data.join("vmlinux.bin"),
        toolchain_rootfs: data.join("toolchains").join("rust.ext4"),
        source_drive: source_img.to_path_buf(),
        scratch_size_bytes: scratch,
        output_drive: output_img.to_path_buf(),
        output_size_bytes: out,
        cache_drive: Some(cache.to_path_buf()),
        persist_cache_from_seal: persist,
        compile_cache: None,
        cache_capture_room: None,
        host_io: jkbase_orch::host_io::BuildIo::unplaced(),
        vcpu_count: 2,
        mem_size_mib: 2048,
        vsock_cid: None,
        timeout: Duration::from_secs(600),
        chroot_base: data.join("bj"),
        cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
        uid: 100_000,
        gid: 100_000,
        parent_cgroup: "jkbase-build".into(),
        cgroup_pids_max: 1024,
        cgroup_mem_max_bytes: 2 << 30,
        cgroup_cpu_max: "200000 100000".into(),
        fsize_limit_bytes: Some(scratch.max(out).max(cache_size)),
        console_log_max_bytes: 1024 * 1024,
        seccomp_filter: None,
        netns: None,
        tap_device: Some(l_tap.clone()),
        guest_mac: Some(l_mac.clone()),
        guest_ip: Some(l_ip.clone()),
        gateway_ip: Some(net.gateway.clone()),
        egress_proxy: Some(net.proxy_url()),
        lang_hint: Some("rust".into()),
        export_layered: true,
        build_function: false,
        build_static: false,
        builder_hint: None,
        dockerfile: None,
        fetch_stage: None,
        build_subdir: None,
        fetch_deadline,
        seal: Some(lease.seal()),
    };
    let exit = BuildVm::run_returning_cache(tag, &cfg, &data.join("run")).await;
    // Every completed run here sealed — signalled, or forced at the deadline — and either
    // way the seal returned the lease before the VM exited.
    let released_at_seal = lease.is_released();
    lease.release().await;
    // Persist what the VM handed back, as-is: this test is about WHAT `build_vm` keeps.
    // Production promotion (`warm_cache::promote`) adds the generation and lock gates on top.
    if let Some(kept) = exit.cache {
        std::fs::rename(&kept.path, cache).expect("promote the returned cache");
    }
    jkbase_orch::build_vm::sweep_cache_leftovers(cache);
    let run = exit.result.expect("build VM run");
    let log = jkbase_orch::build_output::read_capped(
        output_img,
        "/build.log",
        8192,
        jkbase_orch::host_io::IoClass::unplaced_build(),
    )
    .ok()
    .flatten()
    .map(|b| String::from_utf8_lossy(&b).into_owned())
    .unwrap_or_default();
    println!("--- {tag}: {:?} wall={:?}\n{log}", run.outcome, run.wall);
    assert_eq!(
        run.outcome,
        BuildOutcome::Completed,
        "{tag}: VM must complete"
    );
    assert!(
        released_at_seal,
        "{tag}: the seal must return the network lease"
    );
    jkbase_orch::build_output::read_status(
        output_img,
        jkbase_orch::host_io::IoClass::unplaced_build(),
    )
    .ok()
    .flatten()
}

/// Entry names in `dir` of a TEST-owned ext4 image (debugfs, never mounted).
fn debugfs_ls(image: &Path, dir: &str) -> Vec<String> {
    let out = std::process::Command::new("debugfs")
        .arg("-R")
        .arg(format!("ls -p {dir}"))
        .arg(image)
        .output()
        .expect("run debugfs");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split('/').nth(5).map(str::to_string))
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .collect()
}
