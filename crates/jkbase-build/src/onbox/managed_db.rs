//! Co-located managed DB: loopback round-trip across hibernate, and rules.

use super::*;

/// Managed-DB acceptance (P0.5) — the full managed-RhypeDB SERVE path end to end. A
/// real Bun server is built through `run_project_build`; the host then stages the
/// managed-DB sidecars (`_database.json` + a host-baked `_database/schema.rhype`)
/// exactly as the deploy path (`run_inner` + `render_sidecars`) does, resolves the
/// layer plan WITH a forced data disk, and bakes the metadata image. A **real
/// `jkbase-agent` runtime VM** boots: the agent composes the `rhypedb:base` overlay,
/// seeds the schema, starts `rhypedb-server` bound to 127.0.0.1:4200, and the app
/// `fetch`es it (create + read) → HTTP 200 carrying the round-trip row. The DB then has
/// to survive both halves of scale-to-zero: (1) **hibernate→wake** — Pause + full-mem
/// snapshot + SIGKILL, then `restore_from_snapshot` — the restored guest must still serve
/// the row (the real on-demand-wake path; depends on the snapshot-safe CPU template in
/// jkbase-orch/src/vm.rs, without which a modern-host guest #GPs on XSAVE restore and
/// panics ~1s into resume); and (2) a **hard-kill + cold reboot over the SAME data disk**
/// — a fresh VM with no memory snapshot must replay the WAL and serve the row WITHOUT
/// re-seeding, proving on-disk durability + crash recovery independent of the VMM
/// snapshot path.
///
/// JKB_ROOTFS is REQUIRED: the `rhypedb` + `base` shared layers carry dm-verity trees,
/// so the in-guest agent must `veritysetup` them — only the prebuilt apko rootfs (agent
/// as /sbin/init + cryptsetup) can; the hand-rolled minimal rootfs would (correctly)
/// fail those layers closed.
///
///   cargo build -p jkbase-agent --release --target x86_64-unknown-linux-musl
///   OUT=.firecracker/base-rootfs-verity.ext4 \
///       AGENT_BIN=target/x86_64-unknown-linux-musl/release/jkbase-agent \
///       tools/build-runtime-rootfs.sh
///   cargo test -p jkbase-build --no-run
///   sudo env JKB_DATA=/abs/.firecracker JKB_FC_RELEASE=/abs/.firecracker/release-v1.15.1-x86_64 \
///       JKB_BASELAYERS=/abs/.firecracker/baselayers \
///       JKB_AGENT=/abs/target/x86_64-unknown-linux-musl/release/jkbase-agent \
///       JKB_ROOTFS=/abs/.firecracker/base-rootfs-verity.ext4 \
///       <test-bin> --ignored --nocapture managed_db_loopback_roundtrip_survives_hibernate_and_reboot
#[tokio::test]
#[ignore = "managed DB pipeline: needs KVM + root + bun.ext4 + baselayers + verity rootfs (JKB_ROOTFS)"]
async fn managed_db_loopback_roundtrip_survives_hibernate_and_reboot() {
    use jkbase_orch::vm::{VmConfig, VmInstance};

    let Some(fx) = bun_pipeline_build("bundb", 1, Workload::OfflineDatabase).await else {
        return;
    };
    let Some((store_dir, _agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };

    // The verity-capable rootfs (agent as /sbin/init + veritysetup) — without it the
    // dm-verity'd rhypedb/base layers fail closed and the DB never starts.
    let Ok(rootfs) = std::env::var("JKB_ROOTFS").map(PathBuf::from) else {
        eprintln!(
            "skip: set JKB_ROOTFS to the verity-capable agent rootfs (tools/build-runtime-rootfs.sh)"
        );
        return;
    };
    assert!(rootfs.exists(), "JKB_ROOTFS {} missing", rootfs.display());

    // Stage the managed-DB sidecars into the built deployment, mirroring the deploy
    // path: `_database.json` (drives compute_layer_plan + the agent supervisor; the
    // admin token is NEVER in it) and the host-baked schema seeded into the DB meta
    // volume at boot. `run_project_build` is the BUILD half and ignores `[database]`;
    // this test exercises the SERVE half the deploy path hands the agent.
    std::fs::write(
        fx.staged.join("_database.json"),
        r#"{"engine":"rhypedb","schema":"schema.rhype","rules":null}"#,
    )
    .unwrap();
    std::fs::create_dir_all(fx.staged.join("_database")).unwrap();
    std::fs::write(
        fx.staged.join("_database/schema.rhype"),
        "type User {\n    name: String\n}\n",
    )
    .unwrap();

    // Host glue under test: resolve the layer plan WITH a forced data disk (a managed
    // DB MUST have persistent storage — the agent fails closed without /mnt/data) and
    // bake the metadata image (carrying `_database.json` + `_database/` + the device
    // map incl. `data_device`).
    let plan = jkbase_layer_plan::compute_layer_plan(&fx.staged, &store_dir, true, true)
        .expect("compute layer plan with a managed DB + data disk");
    assert!(
        plan.runtime_layers.database.is_some(),
        "_layers.json must map the managed DB overlay (rhypedb:base)"
    );
    assert!(
        plan.runtime_layers.data_device.is_some(),
        "a managed DB forces a data-disk device"
    );

    let meta_img = fx.data.join("dbpipe-metadata.ext4");
    jkbase_layer_plan::build_metadata_image(
        &fx.staged,
        &plan,
        &Default::default(),
        &Default::default(),
        None,
        None,
        None /* l4_facts */,
        &meta_img,
    )
    .expect("build the metadata image");

    // A formatted ext4 data disk attached LAST (after the layers): the agent mounts it
    // at /mnt/data and the DB persists to /mnt/data/volumes/rhypedb-data.
    let data_disk = fx.data.join("dbpipe-data.ext4");
    let _ = std::fs::remove_file(&data_disk);
    sh("truncate", &["-s", "1G", data_disk.to_str().unwrap()])
        .await
        .unwrap();
    sh("mkfs.ext4", &["-F", "-q", data_disk.to_str().unwrap()])
        .await
        .unwrap();

    // Point-to-point tap (clear of jkbuild0's 172.31.x and the other pipeline tests).
    let (tag, host_ip, guest_ip, guest_mac) =
        ("dbpipe", "172.27.0.1", "172.27.0.2", "AA:FC:00:00:27:02");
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
        rootfs_path: rootfs.clone(),
        metadata_image_path: Some(meta_img.clone()),
        layer_paths: plan.layer_paths.clone(),
        data_disk_path: Some(data_disk.clone()),
        vcpu_count: 2,
        mem_size_mib: 1024,
        tap_device: Some(tap.clone()),
        guest_mac: Some(guest_mac.to_string()),
        guest_ip: Some(guest_ip.to_string()),
        gateway_ip: Some(host_ip.to_string()),
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let runtime_dir = fx.data.join("dbpipe-run");

    // --- Cold boot: the DB opens its data dir, binds loopback; the app round-trips it.
    let mut vm = VmInstance::start(tag, &config, &runtime_dir)
        .await
        .expect("runtime VM with a managed DB should start");
    // First request seeds "alpha" + reads it back; 503 (caught) until the DB has opened
    // + bound (cold open), so poll generously.
    let cold = poll_http_200(guest_ip, 80, Duration::from_secs(75)).await;
    eprintln!("[db-e2e] cold-boot body = {cold:?}");

    // --- Hibernate (Pause + full-mem snapshot + SIGKILL) then restore: jkbase's actual
    //     scale-to-zero path. The restored guest resumes from the memory snapshot and
    //     must still serve the row. (Depends on the snapshot-safe CPU template in
    //     jkbase-orch/src/vm.rs — without it, a modern-host guest #GPs in
    //     restore_fpregs_from_fpstate and panics ~1s into resume.)
    let wake = if cold.as_deref() == Some("users=alpha count=1") {
        let snap_dir = fx.data.join("dbpipe-snap");
        let (snap, mem) = vm
            .hibernate(&snap_dir, config.mem_size_mib)
            .await
            .expect("hibernate the managed-DB VM");
        let mut woke =
            VmInstance::restore_from_snapshot(tag, &config, &runtime_dir, &snap, &mem)
                .await
                .expect("restore the managed-DB VM from snapshot");
        let body = poll_http_200(guest_ip, 80, Duration::from_secs(45)).await;
        eprintln!("[db-e2e] hibernate-wake body = {body:?}");
        let _ = woke.stop().await; // hard-kill the restored VM for the cold reboot below
        body
    } else {
        let _ = vm.stop().await;
        None
    };

    // --- Cold reboot over the SAME data disk: a FRESH VM (no memory snapshot) must
    //     replay the WAL and serve the row WITHOUT re-seeding. Proves on-disk durability
    //     + crash recovery, independent of the VMM snapshot path.
    let restart = if wake.as_deref() == Some("users=alpha count=1") {
        let runtime_dir2 = fx.data.join("dbpipe-run2");
        let mut vm2 = VmInstance::start(tag, &config, &runtime_dir2)
            .await
            .expect("fresh runtime VM should reboot over the persistent data disk");
        let body = poll_http_200(guest_ip, 80, Duration::from_secs(60)).await;
        eprintln!("[db-e2e] cold-reboot body = {body:?}");
        let _ = vm2.stop().await;
        body
    } else {
        None
    };

    let _ = sh("ip", &["link", "del", &tap]).await;
    let _ = std::fs::remove_dir_all(&fx.staged);

    assert_eq!(
        cold.as_deref(),
        Some("users=alpha count=1"),
        "cold boot: the app must create + read back a row over loopback (DB reachable at 127.0.0.1:4200)"
    );
    assert_eq!(
        wake.as_deref(),
        Some("users=alpha count=1"),
        "after hibernate→wake (scale-to-zero) the restored DB must still serve the row"
    );
    assert_eq!(
        restart.as_deref(),
        Some("users=alpha count=1"),
        "after a hard-kill + cold reboot the row must still be served (on-disk persistence + DB WAL recovery)"
    );
    println!(
        "PASS: managed DB boots in-VM -> loopback round-trip -> HTTP 200 -> survives hibernate→wake AND hard-kill + cold reboot ({cold:?})"
    );
}

/// The P4 data-plane-authz end-to-end proof: a co-located managed DB booted with a baked
/// `rules.rhype` + the project's PUBLIC JWKS (delivered over the reserved `_db_reach.json`
/// channel, exactly as the deploy path bakes `DbReachFacts.jwks`) ENFORCES default-deny rules
/// against a REAL end-user JWT. The app forwards each request's `Authorization` to the DB
/// `/query`, so presenting / omitting a token minted by the jkbase issuer's `jose` (the exact
/// format `auth.jkbase.app` emits and the engine's `rhypedb-authz` verifies) drives the engine:
///   - authenticated ⇒ create ALLOWED (200) + read returns the row (count=1)
///   - anonymous     ⇒ read filtered to 0, create REFUSED (403: rhypedb ≥0.3.0 answers a rule
///     denial 403; older engines said 500)
/// This exercises the WHOLE jkbase-side chain under test: agent seeds `rules.rhype` + `jwks.json`
/// into the meta volume + sets `RHYPEDB_RULES`/`RHYPEDB_AUTH_JWKS` → the engine verifies the
/// EdDSA JWT offline against the baked JWKS → the rules gate the query. Rules-OFF is already the
/// `managed_db_loopback_*` test above (this is the opt-in that closes the doors).
#[tokio::test]
#[ignore = "P4 rules e2e: needs KVM + root + bun.ext4 + baselayers + verity rootfs (JKB_ROOTFS)"]
async fn managed_db_rules_enforced_e2e() {
    use jkbase_common::config::DbReachFacts;
    use jkbase_control::jose::{Claims, Jwks, SigningKeypair};
    use jkbase_orch::vm::{VmConfig, VmInstance};

    let Some(fx) = bun_pipeline_build("rulesdb", 1, Workload::AuthDatabase).await else {
        return;
    };
    let Some((store_dir, _agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let Ok(rootfs) = std::env::var("JKB_ROOTFS").map(PathBuf::from) else {
        eprintln!(
            "skip: set JKB_ROOTFS to the verity-capable agent rootfs (tools/build-runtime-rootfs.sh)"
        );
        return;
    };
    assert!(rootfs.exists(), "JKB_ROOTFS {} missing", rootfs.display());

    // Mint a real end-user token + its JWKS with the jkbase issuer's jose — byte-identical to
    // what `auth.jkbase.app` emits and what the engine's rhypedb-authz verifies (kid ties them).
    let kp = SigningKeypair::from_seed("rulesproj.0", [7u8; 32]);
    let jwks_json = serde_json::to_string(&Jwks::new(vec![kp.jwk()])).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let token = kp
        .sign(&Claims {
            iss: "https://auth.jkbase.app".into(),
            sub: "user-1".into(),
            aud: "rulesproj".into(),
            iat: now,
            exp: now + 3600,
            jti: "e2e-1".into(),
            claims: None,
        })
        .unwrap();
    let bearer = format!("Bearer {token}");

    // Stage the managed-DB sidecars: schema + a default-deny rule that admits only an
    // authenticated principal, and `_database.json` opting into rules.
    std::fs::write(
        fx.staged.join("_database.json"),
        r#"{"engine":"rhypedb","schema":"schema.rhype","rules":"rules.rhype"}"#,
    )
    .unwrap();
    std::fs::create_dir_all(fx.staged.join("_database")).unwrap();
    std::fs::write(
        fx.staged.join("_database/schema.rhype"),
        "type User {\n    name: String\n}\n",
    )
    .unwrap();
    std::fs::write(
        fx.staged.join("_database/rules.rhype"),
        "match User {\n  allow read, create: if request.auth != null;\n}\n",
    )
    .unwrap();

    let plan = jkbase_layer_plan::compute_layer_plan(&fx.staged, &store_dir, true, true)
        .expect("compute layer plan with a managed DB + data disk");
    assert!(
        plan.runtime_layers.database.is_some(),
        "_layers.json must map the managed DB overlay (rhypedb:base)"
    );

    // The host-authored JWKS rides the reserved channel (`_db_reach.json`), exactly as the
    // deploy path bakes it; the agent seeds it to the meta volume + points RHYPEDB_AUTH_JWKS at
    // it. splice/admin are unused here but are non-forgeable placeholders (co-located tier).
    let db_reach = DbReachFacts {
        splice_secret: "e2e-splice".into(),
        admin_token: "e2e-admin".into(),
        dedicated: false,
        jwks: Some(jwks_json),
    };
    let meta_img = fx.data.join("rulesdb-metadata.ext4");
    jkbase_layer_plan::build_metadata_image(
        &fx.staged,
        &plan,
        &Default::default(),
        &Default::default(),
        None,
        Some(&db_reach),
        None /* l4_facts */,
        &meta_img,
    )
    .expect("build the metadata image (rules + JWKS)");

    let data_disk = fx.data.join("rulesdb-data.ext4");
    let _ = std::fs::remove_file(&data_disk);
    sh("truncate", &["-s", "1G", data_disk.to_str().unwrap()])
        .await
        .unwrap();
    sh("mkfs.ext4", &["-F", "-q", data_disk.to_str().unwrap()])
        .await
        .unwrap();

    let (tag, host_ip, guest_ip, guest_mac) =
        ("rulesdb", "172.28.0.1", "172.28.0.2", "AA:FC:00:00:28:02");
    let tap = format!("jk{tag}");
    let _ = sh("ip", &["link", "del", &tap]).await;
    sh("ip", &["tuntap", "add", "dev", &tap, "mode", "tap"])
        .await
        .unwrap();
    sh("ip", &["addr", "add", &format!("{host_ip}/24"), "dev", &tap])
        .await
        .unwrap();
    sh("ip", &["link", "set", &tap, "up"]).await.unwrap();

    let config = VmConfig {
        firecracker_bin: fx.fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: fx.kernel.clone(),
        rootfs_path: rootfs.clone(),
        metadata_image_path: Some(meta_img.clone()),
        layer_paths: plan.layer_paths.clone(),
        data_disk_path: Some(data_disk.clone()),
        vcpu_count: 2,
        mem_size_mib: 1024,
        tap_device: Some(tap.clone()),
        guest_mac: Some(guest_mac.to_string()),
        guest_ip: Some(guest_ip.to_string()),
        gateway_ip: Some(host_ip.to_string()),
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let runtime_dir = fx.data.join("rulesdb-run");

    let mut vm = VmInstance::start(tag, &config, &runtime_dir)
        .await
        .expect("runtime VM with a rules-on managed DB should start");

    // Readiness: an unauthenticated GET / returns 200 once the DB is up (a denied read is a
    // FILTERED 200, not an error) — so this doubles as the first deny observation. If rules or
    // the JWKS failed to load the engine would exit (fail-closed) → the DB never binds → the app
    // stays 503 → this times out to None and the assert below fails loud.
    let ready = poll_http_200(guest_ip, 80, Duration::from_secs(90)).await;
    eprintln!("[rules-e2e] ready (anon read) = {ready:?}");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    async fn get(
        client: &reqwest::Client,
        ip: &str,
        path: &str,
        bearer: Option<&str>,
    ) -> Option<String> {
        let mut rb = client.get(format!("http://{ip}:80{path}"));
        if let Some(b) = bearer {
            rb = rb.header("authorization", b);
        }
        let r = rb.send().await.ok()?;
        r.text().await.ok()
    }

    // Authenticated: create ALLOWED (200) + read returns the row (count=1).
    let seed_auth = get(&client, guest_ip, "/seed", Some(&bearer)).await;
    eprintln!("[rules-e2e] seed WITH token = {seed_auth:?}");
    let read_auth = get(&client, guest_ip, "/", Some(&bearer)).await;
    eprintln!("[rules-e2e] read WITH token = {read_auth:?}");
    // Anonymous: read filtered to zero, create REFUSED (403: a rule denial).
    let read_anon = get(&client, guest_ip, "/", None).await;
    eprintln!("[rules-e2e] read WITHOUT token = {read_anon:?}");
    let seed_anon = get(&client, guest_ip, "/seed", None).await;
    eprintln!("[rules-e2e] seed WITHOUT token = {seed_anon:?}");

    let _ = vm.stop().await;
    let _ = sh("ip", &["link", "del", &tap]).await;
    let _ = std::fs::remove_dir_all(&fx.staged);

    assert!(
        ready.is_some(),
        "DB must boot + the app must serve (a rules-on engine that couldn't load rules/JWKS \
         exits fail-closed and never binds)"
    );
    assert_eq!(
        seed_auth.as_deref(),
        Some("seed status=200\n"),
        "authenticated create must be ALLOWED by the rule (request.auth != null)"
    );
    assert_eq!(
        read_auth.as_deref(),
        Some("count=1 status=200\n"),
        "authenticated read must see the created row"
    );
    assert_eq!(
        read_anon.as_deref(),
        Some("count=0 status=200\n"),
        "anonymous read must be DEFAULT-DENIED (the row filtered out) — the whole point of P4"
    );
    assert_eq!(
        seed_anon.as_deref(),
        Some("seed status=403\n"),
        "anonymous create must be REFUSED (a denied write fails loud, as 403 Forbidden)"
    );
    println!(
        "PASS: P4 rules enforced in-VM — authenticated create/read ALLOWED, anonymous read \
         filtered + write refused (baked rules.rhype + reserved-channel JWKS)"
    );
}
