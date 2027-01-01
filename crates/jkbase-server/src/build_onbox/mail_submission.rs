//! Managed mail M3 on a real microVM: SMTP submission on the host gateway (`172.16.0.1:587`).

use super::*;
use base64::Engine as _;
use jkbase_control::mail::attest::serve_attest;
use jkbase_control::mail::edge::{EdgeState, edge_router};
use jkbase_control::mail::peer::PeerRules;
use jkbase_control::store::test_support::mail_sender;
use jkbase_control::store::{GATEWAY_KEY_ID, SendState, VmAllocation};
use jkbase_mail::api::ApiState;
use jkbase_mail::backend::capture::CaptureBackend;
use jkbase_mail::policy::UdsPolicyClient;
use jkbase_mail::spool::Spool;
use jkbase_mail::submission::{self, SubmissionOptions};
use jkbase_mail::worker::Worker;
use std::sync::Arc;

const PROJECT: &str = "mailsub";
const TENANT: &str = "t-mailsub";
const HOST: &str = "acme.example";
const GATEWAY: &str = "172.16.0.1";
/// A runtime slot far from what a dev server on this box hands out: `tap200`, `172.16.0.202`.
const SLOT: u8 = 202;

/// A real app VM, booted the way the deploy path boots one (a `tapN` on `jkbr0`, bridge port
/// isolation, the per-TAP ebtables source guard: `tap::setup_tap`), talks SMTP to the REAL
/// submission listener on `172.16.0.1:587` from its own Bun code, through the REAL `JKRUNFW` and
/// weak-host rules (`tools/setup-bridge.sh`). Behind the listener: the real edge protocol to a
/// control store over its socket, the spool, the worker and a capture backend. Proves:
///
/// - the VM submits with no credentials and the send is its project's, under the gateway key,
///   with our directive header stripped before the provider sees it; the server named the
///   project from the accepted socket itself (attestation with the production rules: local end
///   `172.16.0.1:587`, peer on the bridge), never from an address the edge reported;
/// - `AUTH PLAIN` with the project's own key is accepted, a key of another project refused;
/// - the same address is refused once it is a DB VM's (`<p>.db`) or nobody's;
/// - a connection reaching `172.16.0.1:587` from off the bridge (here: the host's own loopback)
///   is dropped by the weak-host rule.
///
///   sudo tools/setup-bridge.sh   # jkbr0 + JKRUNFW, with :587
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… JKB_ROOTFS=… \
///       <test-bin> --ignored --nocapture mail_submission_from_a_real_vm
#[tokio::test]
#[ignore = "mail submission e2e: needs KVM + root + bun.ext4 + baselayers + JKB_ROOTFS + `tools/setup-bridge.sh`"]
async fn mail_submission_from_a_real_vm() {
    use jkbase_orch::vm::{VmConfig, VmInstance};

    if !bridge_has_submission().await {
        eprintln!("skip: jkbr0/JKRUNFW lack the :587 rule — run sudo tools/setup-bridge.sh");
        return;
    }
    let Some(fx) = bun_pipeline_build(PROJECT, 1, Workload::SmtpClient).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };

    // ---- The control store and the edge behind the listener ---------------------------------
    let dir = fx.data.join("mailsub-mail");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("control.redb")).unwrap();
    let now = jkbase_mail::now_unix();
    let key = mail_sender(&store, PROJECT, TENANT, HOST, true, now);
    let foreign_key = mail_sender(&store, "mailsub2", TENANT, "other.example", true, now);
    let (tap, ip, mac) = crate::tap::slot_identity(SLOT);
    let alloc = |vm_id: &str| {
        store
            .save_vm_allocation(&VmAllocation {
                project_id: vm_id.into(),
                ip: ip.clone(),
                tap_device: tap.clone(),
                mac: mac.clone(),
                host_id: String::new(),
                placement_epoch: 0,
                // Allocated now, before the VM boots, as a deploy does.
                held_since: Some(jkbase_control::host_clock::HeldSince::now("")),
            })
            .unwrap()
    };
    alloc(PROJECT);

    let sock = dir.join("edge.sock");
    let edge = Arc::new(EdgeState::new(
        store.clone(),
        "m.jkbase.test",
        Arc::new(tokio::sync::Notify::new()),
    ));
    let uds = tokio::net::UnixListener::bind(&sock).unwrap();
    let router = edge_router(edge.clone());
    let policy_server = tokio::spawn(async move {
        axum::serve(uds, router).await.unwrap();
    });
    // Attestation with the production rules: the peer is read from the accepted socket, which
    // must be on 172.16.0.1:587 from a bridge address.
    let attest_uds = std::os::unix::net::UnixListener::bind(
        jkbase_common::mail_attest::attest_socket_path(&sock),
    )
    .unwrap();
    let attest_server = tokio::spawn(serve_attest(
        attest_uds,
        edge,
        PeerRules::submission(),
        |_| true,
    ));
    let policy = Arc::new(UdsPolicyClient::new(&sock));
    let spool = Arc::new(Spool::open(dir.join("spool")).await.unwrap());
    let capture = Arc::new(CaptureBackend::new(dir.join("capture")).unwrap());
    let worker = Worker::new(spool.clone(), policy.clone(), capture.clone());
    let state = Arc::new(ApiState::new(policy, spool, worker.wake_handle()));
    let listener = tokio::net::TcpListener::bind((GATEWAY, 587))
        .await
        .expect("bind 172.16.0.1:587 (is a jkbase-mail edge already serving it?)");
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let opts = SubmissionOptions {
        hostname: "mail.jkbase.test".into(),
        max_connections: 64,
        per_vm: 8,
        per_tenant: 32,
        drain_grace: Duration::from_secs(1),
    };
    let listener_task = tokio::spawn(submission::run(listener, opts, state, stop_rx));

    // ---- The app VM, on the bridge as the deploy path puts it -------------------------------
    let images = layered_images(&fx, &store_dir, &agent_bin, "mailsub");
    let (role, kind) = (
        crate::vm_identity::VmRole::App,
        crate::vm_launch::Kind::Earlier,
    );
    crate::tap::setup_tap(&tap, role, kind)
        .await
        .expect("setup_tap (bridge, isolation, source guard)");
    let config = VmConfig {
        firecracker_bin: fx.fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: fx.kernel.clone(),
        rootfs_path: images.rootfs,
        metadata_image_path: Some(images.metadata),
        layer_paths: images.layers,
        data_disk_path: None,
        vcpu_count: 2,
        mem_size_mib: 1024,
        tap_device: Some(tap.clone()),
        guest_mac: Some(mac.clone()),
        guest_ip: Some(ip.clone()),
        gateway_ip: Some(GATEWAY.to_string()),
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let mut vm = VmInstance::start("mailsub", &config, &fx.data.join("mailsub-run"))
        .await
        .expect("app VM should start");
    let ready = poll_http_200(&ip, 80, Duration::from_secs(60)).await;

    let outcome = async {
        assert!(ready.is_some(), "the app VM must serve HTTP 200");
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let smtp = |cmds: Vec<String>| {
            let (http, url) = (http.clone(), format!("http://{ip}/smtp"));
            async move {
                let r: Vec<String> = http
                    .post(url)
                    .json(&cmds)
                    .send()
                    .await
                    .expect("POST /smtp")
                    .json()
                    .await
                    .expect("replies");
                // The commands carry the test keys: log the replies only.
                eprintln!("[mailsub] -> {r:?}");
                r
            }
        };
        let message = "From: Acme <receipts@acme.example>\r\nTo: success@simulator.amazonses.com\r\n\
                       Subject: M3 on-box\r\nJkbase-Mail-Stream: transactional\r\n\r\n\
                       Sent from a microVM.\r\n.";
        let send = |auth: Option<String>| {
            let mut c = vec!["EHLO vm".to_string()];
            c.extend(auth.map(|a| format!("AUTH PLAIN {a}")));
            c.extend([
                "MAIL FROM:<receipts@acme.example>".into(),
                "RCPT TO:<success@simulator.amazonses.com>".into(),
                "DATA".into(),
                message.to_string(),
            ]);
            c
        };
        let plain =
            |k: &str| base64::engine::general_purpose::STANDARD.encode(format!("\0vm\0{k}"));

        // 1. No credentials: the address is the identity.
        let r = smtp(send(None)).await;
        assert!(r[0].starts_with("220 "), "{r:?}");
        let last = r.last().unwrap();
        let send_id = last
            .strip_prefix("250 2.0.0 queued as ")
            .and_then(|t| t.split_whitespace().next())
            .unwrap_or_else(|| panic!("{r:?}"))
            .to_string();
        let rec = store.get_mail_send(&send_id).unwrap().unwrap();
        assert_eq!(
            (rec.project_id.as_str(), rec.key_id.as_str()),
            (PROJECT, GATEWAY_KEY_ID)
        );
        worker.tick(jkbase_mail::now_unix()).await.unwrap();
        let rec = store.get_mail_send(&send_id).unwrap().unwrap();
        assert!(
            matches!(rec.state, SendState::Submitted { .. }),
            "{:?}",
            rec.state
        );
        let got = capture.captured();
        assert_eq!(got.len(), 1);
        let raw = String::from_utf8_lossy(&got[0].raw).to_ascii_lowercase();
        assert!(!raw.contains("jkbase-mail-stream"), "directive stripped");
        assert!(raw.contains("sent from a microvm."));

        // 2. AUTH with the project's own key; 3. with another project's key.
        let r = smtp(send(Some(plain(&key)))).await;
        assert!(r.iter().any(|l| l.starts_with("235 ")), "{r:?}");
        assert!(
            r.last().unwrap().starts_with("250 2.0.0 queued as "),
            "{r:?}"
        );
        let r = smtp(send(Some(plain(&foreign_key)))).await;
        assert!(r.last().unwrap().starts_with("535 "), "{r:?}");

        // 4. The same address as a DB VM's (the app VM gone, the slot reused); 5. as nobody's.
        assert!(store.remove_vm_allocation(PROJECT).unwrap());
        alloc(&format!("{PROJECT}.db"));
        let r = smtp(send(None)).await;
        assert!(
            r[0].starts_with("554 "),
            "a DB VM is refused at the banner: {r:?}"
        );
        assert!(
            store
                .remove_vm_allocation(&format!("{PROJECT}.db"))
                .unwrap()
        );
        let r = smtp(send(None)).await;
        assert!(
            r[0].starts_with("554 "),
            "an unknown address is refused: {r:?}"
        );

        // 6. Off the bridge: the weak-host rule drops it before the listener sees it.
        let off = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::TcpStream::connect((GATEWAY, 587)),
        )
        .await;
        assert!(
            !matches!(off, Ok(Ok(_))),
            "172.16.0.1:587 must not be reachable from off the bridge"
        );
    };
    let res = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(outcome)).await;

    let _ = vm.stop().await;
    let _ = sh("ip", &["link", "del", &tap]).await;
    let _ = stop.send(true);
    let _ = listener_task.await;
    policy_server.abort();
    attest_server.abort();
    let _ = std::fs::remove_dir_all(&fx.staged);
    if let Err(p) = res {
        std::panic::resume_unwind(p);
    }
    println!(
        "PASS: mail submission from a real microVM on jkbr0 (gateway, AUTH, DB/unknown/off-bridge refused)"
    );
}

/// `jkbr0` exists and `tools/setup-bridge.sh` has opened `:587` on it (the rules under test).
async fn bridge_has_submission() -> bool {
    let ok = |args: &'static [&'static str]| async move {
        tokio::process::Command::new(args[0])
            .args(&args[1..])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success())
    };
    ok(&["ip", "link", "show", "jkbr0"]).await
        && ok(&[
            "iptables",
            "-w",
            "-C",
            "JKRUNFW",
            "-d",
            "172.16.0.1",
            "-p",
            "tcp",
            "--dport",
            "587",
            "-j",
            "ACCEPT",
        ])
        .await
        && ok(&[
            "iptables",
            "-w",
            "-C",
            "INPUT",
            "!",
            "-i",
            "jkbr0",
            "-d",
            "172.16.0.1",
            "-p",
            "tcp",
            "--dport",
            "587",
            "-j",
            "DROP",
        ])
        .await
}
