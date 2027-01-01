//! Hibernate/restore durability: CAS rootfs across a redeploy, and wake-on-WS.

use super::*;

/// The load-bearing proof for `docs/rootfs-cas-snapshot-durability.md`: a base-image
/// redeploy must NOT brick a hibernated project. Boots a real microVM from the
/// CONTENT-ADDRESSED rootfs path, hibernates it, then simulates a redeploy by minting a
/// NEW rootfs blob alongside the old one (the old in-place rewrite would have poisoned the
/// snapshot here), and restores the snapshot — which must still serve HTTP 200 against the
/// RETAINED immutable blob. Finally asserts the GC is reference-counted (keeps a referenced
/// blob; reaps an unreferenced one). Mirrors the managed-DB hibernate/restore harness.
///
///   cargo test -p jkbase-server --no-run
///   sudo env JKB_DATA=/abs/jkbob JKB_FC_RELEASE=/abs/.../release-v1.15.1-x86_64 \
///       JKB_BASELAYERS=/abs/baselayers JKB_AGENT=/abs/jkbase-agent \
///       JKB_ROOTFS=/abs/base-rootfs.ext4 \
///       <test-bin> --ignored --nocapture cas_rootfs_survives_simulated_base_image_redeploy
#[tokio::test]
#[ignore = "needs KVM + root + baked bun.ext4 + JKB_ROOTFS; proves CAS rootfs durability across a redeploy"]
async fn cas_rootfs_survives_simulated_base_image_redeploy() {
    use jkbase_orch::vm::{VmConfig, VmInstance};

    let Some(fx) = bun_pipeline_build("casredeploy", 1, Workload::OfflineNoDep).await else {
        return;
    };
    let Some((store_dir, _agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let Ok(rootfs) = std::env::var("JKB_ROOTFS").map(PathBuf::from) else {
        eprintln!("skip: set JKB_ROOTFS to the agent rootfs (tools/build-runtime-rootfs.sh)");
        return;
    };
    assert!(rootfs.exists(), "JKB_ROOTFS {} missing", rootfs.display());

    // Plain server (no managed DB, no data disk): layer plan + metadata image.
    let plan = crate::layer_plan::compute_layer_plan(&fx.staged, &store_dir, false, true)
        .expect("compute layer plan for a plain server");
    let meta_img = fx.data.join("casredeploy-metadata.ext4");
    crate::layer_plan::build_metadata_image(
        &fx.staged,
        &plan,
        &Default::default(),
        &Default::default(),
        None,
        None,
        None, /* l4_facts */
        &meta_img,
    )
    .expect("build the metadata image");

    // Content-address the rootfs exactly as server startup does — this is blob "A".
    let cas_dir = fx.data.join("base-rootfs");
    let (rootfs_a, hash_a) =
        crate::rootfs_cas::place(&rootfs, &cas_dir).expect("CAS-place rootfs A");
    eprintln!(
        "[cas-e2e] rootfs A = {} ({}…)",
        rootfs_a.display(),
        &hash_a[..12]
    );

    // Point-to-point tap on its own /24 (clear of the other pipeline tests).
    let (tag, host_ip, guest_ip, guest_mac) = (
        "casredeploy",
        "172.28.0.1",
        "172.28.0.2",
        "AA:FC:00:00:28:02",
    );
    let tap = format!("jk{tag}");
    let _ = sh("ip", &["link", "del", &tap]).await;
    sh("ip", &["tuntap", "add", "dev", &tap, "mode", "tap"])
        .await
        .unwrap();
    sh(
        "ip",
        &["addr", "add", &format!("{host_ip}/24"), "dev", &tap],
    )
    .await
    .unwrap();
    sh("ip", &["link", "set", &tap, "up"]).await.unwrap();

    let cfg_a = VmConfig {
        firecracker_bin: fx.fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: fx.kernel.clone(),
        rootfs_path: rootfs_a.clone(),
        metadata_image_path: Some(meta_img.clone()),
        layer_paths: plan.layer_paths.clone(),
        data_disk_path: None,
        vcpu_count: 2,
        mem_size_mib: 1024,
        tap_device: Some(tap.clone()),
        guest_mac: Some(guest_mac.to_string()),
        guest_ip: Some(guest_ip.to_string()),
        gateway_ip: Some(host_ip.to_string()),
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let runtime_dir = fx.data.join("casredeploy-run");

    // --- Cold boot from the CAS rootfs path (proves base-rootfs/<hash>.ext4 boots + serves).
    let mut vm = VmInstance::start(tag, &cfg_a, &runtime_dir)
        .await
        .expect("VM should boot from the content-addressed rootfs path");
    let cold = poll_http_200(guest_ip, 80, Duration::from_secs(75)).await;
    eprintln!(
        "[cas-e2e] cold-boot from CAS rootfs → 200 = {}",
        cold.is_some()
    );
    assert!(
        cold.is_some(),
        "VM booted from the CAS rootfs must serve HTTP 200"
    );

    // --- Hibernate: the snapshot bakes rootfs path A.
    let snap_dir = fx.data.join("casredeploy-snap");
    let (snap, mem) = vm.hibernate(&snap_dir, 1024).await.expect("hibernate");

    // --- Simulate a base-image redeploy: a changed agent ⇒ different rootfs bytes ⇒ a NEW
    //     CAS blob "B" minted ALONGSIDE A. The OLD in-place rewrite would have clobbered the
    //     one fixed path and poisoned this snapshot; CAS keeps A immutable + retained.
    let tweaked = fx.data.join("rootfs-b.ext4");
    std::fs::copy(&rootfs, &tweaked).unwrap();
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&tweaked)
            .unwrap();
        f.write_all(b"\0simulated-redeploy").unwrap();
    }
    let (_rootfs_b, hash_b) =
        crate::rootfs_cas::place(&tweaked, &cas_dir).expect("CAS-place rootfs B");
    assert_ne!(
        hash_a, hash_b,
        "a changed agent must mint a new rootfs hash"
    );
    assert!(
        rootfs_a.exists(),
        "the OLD rootfs blob MUST be retained so the snapshot can restore"
    );
    eprintln!(
        "[cas-e2e] redeploy minted rootfs B ({}…); A retained = {}",
        &hash_b[..12],
        rootfs_a.exists()
    );

    // --- Restore the snapshot AFTER the redeploy. Byte-correct against the retained immutable
    //     A → still serves 200. THIS is the durability the fix delivers.
    let mut woke = VmInstance::restore_from_snapshot(tag, &cfg_a, &runtime_dir, &snap, &mem)
        .await
        .expect("restore from snapshot against the retained CAS rootfs blob");
    let restored = poll_http_200(guest_ip, 80, Duration::from_secs(45)).await;
    eprintln!(
        "[cas-e2e] restore-after-redeploy → 200 = {}",
        restored.is_some()
    );
    let _ = woke.stop().await;
    assert!(
        restored.is_some(),
        "restore against the retained CAS blob must still serve 200 after a redeploy"
    );

    // --- GC is reference-counted: A is kept while referenced, reaped once it isn't (at which
    //     point a wake fails OPEN to a cold boot from B — see the decision unit test).
    let keep_both: std::collections::HashSet<String> =
        [hash_a.clone(), hash_b.clone()].into_iter().collect();
    let removed = crate::rootfs_cas::gc(&cas_dir, &keep_both).unwrap();
    assert!(
        removed.is_empty() && rootfs_a.exists(),
        "GC must keep a referenced blob"
    );
    let keep_b_only: std::collections::HashSet<String> = [hash_b].into_iter().collect();
    let removed = crate::rootfs_cas::gc(&cas_dir, &keep_b_only).unwrap();
    assert_eq!(
        removed,
        vec![hash_a],
        "GC must reap the now-unreferenced blob"
    );
    assert!(!rootfs_a.exists(), "the reaped blob must be gone");

    let _ = sh("ip", &["link", "del", &tap]).await;
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: CAS rootfs durability — boot from CAS path + restore against retained blob after a simulated redeploy + reference-counted GC"
    );
}

/// wake-on-WS activity re-stamp — END TO END through a real microVM. Boots the WebSocket
/// tenant (Bun `/ws` echo + `/events` SSE), stands up the REAL edge proxy in front of it, and
/// drives real connections, asserting the shared ActivityTracker behaves as wake-on-WS needs:
///   1. an ACTIVE WebSocket (frames flowing) keeps activity fresh — the VM would NOT hibernate
///      mid-session;
///   2. an idle-but-OPEN WebSocket (no frames) lets activity go STALE — an open socket does
///      not pin the VM warm (traffic-driven, not socket-pinned);
///   3. an ACTIVE SSE stream keeps activity fresh via the ActivityBody wrapper.
/// Each active phase runs past the 30s re-stamp throttle so a re-stamp must actually re-fire.
///
///   cargo test -p jkbase-server --no-run
///   sudo env JKB_DATA=... JKB_FC_RELEASE=... JKB_BASELAYERS=... JKB_AGENT=... JKB_ROOTFS=... \
///       <test-bin> --ignored --nocapture wake_on_ws_restamp_e2e
#[tokio::test]
#[ignore = "wake-on-WS e2e: needs KVM + root + bun.ext4 + baselayers + JKB_ROOTFS"]
async fn wake_on_ws_restamp_e2e() {
    use jkbase_orch::vm::{VmConfig, VmInstance};
    use jkbase_proxy::{DomainTarget, ProxyConfig, new_domain_map, new_routing_table};
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::RwLock;
    use tokio::time::timeout;

    let Some(fx) = bun_pipeline_build("wsecho", 1, Workload::WebSocket).await else {
        return;
    };
    let Some((store_dir, _agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let rootfs_img = match std::env::var("JKB_ROOTFS").map(PathBuf::from) {
        Ok(p) if p.exists() => p,
        _ => {
            eprintln!("skip: set JKB_ROOTFS to the verity-capable agent rootfs");
            return;
        }
    };

    // --- Layer plan + metadata image + boot the tenant VM (mirror boot_layered_and_curl). ---
    let plan = crate::layer_plan::compute_layer_plan(&fx.staged, &store_dir, false, true)
        .expect("compute layer plan");
    let meta_img = fx.data.join("wsecho-metadata.ext4");
    crate::layer_plan::build_metadata_image(
        &fx.staged,
        &plan,
        &Default::default(),
        &Default::default(),
        None,
        None,
        None,
        &meta_img,
    )
    .expect("build metadata image");

    let (tag, host_ip, guest_ip, guest_mac) =
        ("wsecho", "172.30.0.1", "172.30.0.2", "AA:FC:00:00:30:02");
    let tap = format!("jk{tag}");
    let _ = sh("ip", &["link", "del", &tap]).await;
    sh("ip", &["tuntap", "add", "dev", &tap, "mode", "tap"])
        .await
        .unwrap();
    sh(
        "ip",
        &["addr", "add", &format!("{host_ip}/24"), "dev", &tap],
    )
    .await
    .unwrap();
    sh("ip", &["link", "set", &tap, "up"]).await.unwrap();

    let config = VmConfig {
        firecracker_bin: fx.fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: fx.kernel.clone(),
        rootfs_path: rootfs_img.clone(),
        metadata_image_path: Some(meta_img.clone()),
        layer_paths: plan.layer_paths.clone(),
        data_disk_path: None,
        vcpu_count: 2,
        mem_size_mib: 1024,
        tap_device: Some(tap.clone()),
        guest_mac: Some(guest_mac.to_string()),
        guest_ip: Some(guest_ip.to_string()),
        gateway_ip: Some(host_ip.to_string()),
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let runtime_dir = fx.data.join("wsecho-run");
    let mut vm = VmInstance::start(tag, &config, &runtime_dir)
        .await
        .expect("ws echo VM should start");
    assert!(
        poll_http_200(guest_ip, 80, Duration::from_secs(90))
            .await
            .is_some(),
        "ws echo app never became HTTP-ready"
    );

    // --- Stand up the real edge proxy in front of the VM. ---
    let domains = new_domain_map();
    domains.write().await.insert(
        "wsecho".to_string(),
        DomainTarget {
            project_id: "wsecho".to_string(),
            site: None,
            acme_delegation: None,
        },
    );
    let routes = new_routing_table();
    routes
        .write()
        .await
        .insert("wsecho".to_string(), guest_ip.to_string());
    let tracker: jkbase_proxy::ActivityTracker = Arc::new(RwLock::new(HashMap::new()));
    let proxy_port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg = ProxyConfig {
        http_port: proxy_port,
        https_port: None,
        platform_domain: "test.local".to_string(),
        cert_manager: None,
        api_addr: None,
        storage: None,
        auth_addr: None,
        mail_addr: None,
        domains: Some(domains),
        activity_tracker: Some(tracker.clone()),
        wake_callback: None,
        db_wake_callback: None,
        backend_port: 80,
        relay_idle_timeout: Duration::from_secs(600),
        max_concurrent_upgrades: 64,
        http_listener: None,
        https_listener: None,
        db_auth_callback: None,
        db_relay_registry: None,
        db_max_concurrent: 1024,
        db_preauth_max: 256,
        db_preauth_per_ip_max: 32,
        db_max_per_project: 64,
        static_edge: None,
        mail_setup: false,
        files: None,
        vm_ends: Default::default(),
        mail_dav: None,
    };
    let shutdown = tokio_util::sync::CancellationToken::new();
    let proxy = tokio::spawn(jkbase_proxy::serve(cfg, routes, shutdown.clone()));

    async fn dial(port: u16) -> TcpStream {
        for _ in 0..100 {
            if let Ok(s) = TcpStream::connect(("127.0.0.1", port)).await {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("proxy never came up on {port}");
    }
    // A masked WebSocket text frame — client→server frames MUST be masked (RFC 6455 §5.3).
    fn ws_frame(payload: &[u8]) -> Vec<u8> {
        let mask = [0x21u8, 0x9a, 0x37, 0xc5];
        let mut f = vec![0x81, 0x80 | payload.len() as u8];
        f.extend_from_slice(&mask);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        f
    }
    async fn stamp_age(t: &jkbase_proxy::ActivityTracker) -> Option<Duration> {
        t.read().await.get("wsecho").map(|i| i.elapsed())
    }

    // === (1) ACTIVE WS keeps activity fresh: send frames for ~35s (past the 30s throttle). ===
    let mut ws = dial(proxy_port).await;
    ws.write_all(
        b"GET /ws HTTP/1.1\r\n\
          Host: wsecho.test.local\r\n\
          Connection: Upgrade\r\n\
          Upgrade: websocket\r\n\
          Sec-WebSocket-Version: 13\r\n\
          Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
    )
    .await
    .unwrap();
    {
        let mut buf = [0u8; 1024];
        let mut seen = Vec::new();
        loop {
            let n = timeout(Duration::from_secs(10), ws.read(&mut buf))
                .await
                .expect("101 read timeout")
                .unwrap();
            assert!(n > 0, "backend closed before 101");
            seen.extend_from_slice(&buf[..n]);
            if seen.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        assert!(
            String::from_utf8_lossy(&seen).starts_with("HTTP/1.1 101"),
            "expected WS 101, got: {:?}",
            String::from_utf8_lossy(&seen)
        );
    }
    let mut got_echo = false;
    let active_deadline = Instant::now() + Duration::from_secs(35);
    while Instant::now() < active_deadline {
        ws.write_all(&ws_frame(b"tick")).await.unwrap();
        let mut buf = [0u8; 256];
        if let Ok(Ok(n)) = timeout(Duration::from_millis(500), ws.read(&mut buf)).await
            && n > 0
        {
            got_echo = true;
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    assert!(
        got_echo,
        "Bun WS app must echo frames (proves the upgrade relayed correctly)"
    );
    let a = stamp_age(&tracker).await;
    assert!(
        a.map(|x| x < Duration::from_secs(31)).unwrap_or(false),
        "an ACTIVE WS must keep activity fresh (age={a:?}) — else it would hibernate mid-session"
    );

    // === (2) idle-but-OPEN WS lets activity go stale (a socket must not pin the VM warm). ===
    tokio::time::sleep(Duration::from_secs(35)).await;
    let a = stamp_age(&tracker).await;
    assert!(
        a.map(|x| x > Duration::from_secs(33)).unwrap_or(false),
        "an idle-but-open WS must let activity go stale (age={a:?}) — a socket must not pin warm"
    );

    // === (3) ACTIVE SSE keeps activity fresh via ActivityBody: stream ~40s (past the throttle). ===
    let mut sse = dial(proxy_port).await;
    sse.write_all(
        b"GET /events HTTP/1.1\r\n\
          Host: wsecho.test.local\r\n\
          Accept: text/event-stream\r\n\
          Connection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let mut got_tick = false;
    let sse_deadline = Instant::now() + Duration::from_secs(40);
    let mut buf = [0u8; 512];
    while Instant::now() < sse_deadline {
        if let Ok(Ok(n)) = timeout(Duration::from_secs(2), sse.read(&mut buf)).await
            && n > 0
        {
            got_tick = true;
        }
    }
    assert!(got_tick, "SSE stream must deliver frames");
    let a = stamp_age(&tracker).await;
    assert!(
        a.map(|x| x < Duration::from_secs(31)).unwrap_or(false),
        "an ACTIVE SSE stream must keep activity fresh via ActivityBody (age={a:?})"
    );

    // --- teardown ---
    shutdown.cancel();
    let _ = timeout(Duration::from_secs(10), proxy).await;
    let _ = vm.stop().await;
    let _ = sh("ip", &["link", "del", &tap]).await;
}
