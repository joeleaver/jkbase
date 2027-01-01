//! On-box: the rules against the real iptables, and packets of real uids. No VM.
//!
//!   cargo test -p jkbase-server --no-run
//!   sudo tools/onbox-ns.sh <test-bin> --ignored --exact --nocapture vmm_fence::onbox::vmm_fence_onbox
//!
//! Flushes the table `mangle`. **Refuses** to run in the machine's own network namespace: `onbox-ns.sh`
//! gives it one, which ends with it. Needs root, and `setpriv` and `bash`.

use super::*;
use std::net::{TcpListener, UdpSocket};

async fn iptables(cmd: &str, args: &str) -> String {
    let mut all = vec!["-w", "-t", "mangle"];
    all.extend(args.split(' '));
    run(cmd, &all, "").await.unwrap()
}

/// Whether a process of `uid` gets through to `port` of `host`.
async fn connects(uid: u32, host: &str, port: u16) -> bool {
    let uid = uid.to_string();
    let script = format!("exec 3<>/dev/tcp/{host}/{port}");
    let args = ["--reuid", &uid, "--regid", &uid, "--clear-groups"];
    let tried = Command::new("timeout")
        .args(["1", "setpriv"])
        .args(args)
        .args(["bash", "-c", &script])
        .stderr(Stdio::null())
        .status();
    tried.await.unwrap().success()
}

/// Whether a datagram of `uid`'s arrives at `to`.
async fn arrives(uid: u32, host: &str, to: &UdpSocket) -> bool {
    let uid = uid.to_string();
    let script = format!(
        "echo x > /dev/udp/{host}/{}",
        to.local_addr().unwrap().port()
    );
    let args = ["--reuid", &uid, "--regid", &uid, "--clear-groups"];
    let _ = Command::new("setpriv")
        .args(args)
        .args(["bash", "-c", &script])
        .stderr(Stdio::null())
        .status()
        .await
        .unwrap();
    to.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    to.recv(&mut [0; 8]).is_ok()
}

#[tokio::test]
#[ignore = "on-box: needs root and a machine for tests"]
async fn vmm_fence_onbox() {
    let net = |who: &str| std::fs::read_link(format!("/proc/{who}/ns/net")).unwrap();
    assert_ne!(net("self"), net("1"), "start it with tools/onbox-ns.sh");

    let uids = [90_000, 200_002, 200_254, 210_002, 210_254];
    let others = [
        0, 1000, 89_999, 90_001, 100_000, 200_001, 200_255, 210_001, 210_255,
    ];
    for host in ["127.0.0.1", "::1"] {
        let tcp = TcpListener::bind((host, 0)).unwrap();
        let (port, udp) = (
            tcp.local_addr().unwrap().port(),
            UdpSocket::bind((host, 0)).unwrap(),
        );
        for cmd in ["iptables", "ip6tables"] {
            iptables(cmd, "-F").await;
        }
        for uid in uids {
            assert!(connects(uid, host, port).await, "{uid}: without the rules");
            assert!(arrives(uid, host, &udp).await, "{uid}: without the rules");
        }
        assert!(stand().await.unwrap());
        assert!(!stand().await.unwrap(), "they read back as they were set");
        for uid in uids {
            assert!(!connects(uid, host, port).await, "{uid} to {host}");
            assert!(!arrives(uid, host, &udp).await, "{uid} to {host}");
        }
        for uid in others {
            assert!(connects(uid, host, port).await, "{uid} to {host}");
            assert!(arrives(uid, host, &udp).await, "{uid} to {host}");
        }
    }

    for cmd in ["iptables", "ip6tables"] {
        iptables(cmd, "-A OUTPUT -p udp -j ACCEPT").await;
        for (what, how) in [
            ("flushed", "-F JKJAILOUT"),
            ("unhooked", "-D OUTPUT -j JKJAILOUT"),
            ("passed by", "-I OUTPUT -p tcp -j ACCEPT"),
            ("passed by inside", "-I JKJAILOUT -j RETURN"),
            ("hooked twice", "-A OUTPUT -j JKJAILOUT"),
        ] {
            iptables(cmd, how).await;
            assert!(stand().await.unwrap(), "{cmd}, {what}");
            assert!(!stand().await.unwrap(), "{cmd}, {what}: put back");
        }
        let left = iptables(cmd, "-S OUTPUT").await;
        for others in ["-p udp -j ACCEPT", "-p tcp -j ACCEPT"] {
            assert_eq!(left.matches(others).count(), 1, "{left}");
        }
        assert_eq!(left.matches(CHAIN).count(), 1, "{left}");
        // As the runbook removes them (docs/self-hosting.md).
        for how in ["-D OUTPUT -j JKJAILOUT", "-F JKJAILOUT", "-X JKJAILOUT"] {
            iptables(cmd, how).await;
        }
        assert!(!iptables(cmd, "-S").await.contains(CHAIN));
    }
    before_launch(200_002).await.unwrap();
    assert!(!stand().await.unwrap(), "a launch puts them up");
}
