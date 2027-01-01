//! On-box: the mail fence against the real iptables and ebtables, whose listings the rest of the
//! tests only imitate. No VM; packets are for the test with one.
//!
//!   cargo test -p jkbase-server --no-run
//!   sudo tools/onbox-ns.sh <test-bin> --ignored --nocapture mail_fence_onbox
//!
//! Flushes `INPUT` of the `mangle` table and `PREROUTING` of ebtables' `nat`, by `onbox-ns.sh`
//! those of a network namespace of its own; without it, only on a machine for tests. **Refuses** one
//! with anything of a jkbase on it. Needs root. The bridge `jkbr0` and all rules are its own, and
//! are removed at the end.

use super::*;
use crate::mail_vm::onbox::world::{clean_rules, in_the_way, run};

const OCTET: u8 = 250;

async fn up(tap: &str) -> bool {
    let flags = std::fs::read_to_string(format!("/sys/class/net/{tap}/flags")).unwrap();
    let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).unwrap();
    flags & 1 == 1
}

struct Bridge;

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = std::process::Command::new("ip")
            .args(["link", "del", slot_identity(OCTET).0.as_str()])
            .status();
        let _ = std::process::Command::new("ip")
            .args(["link", "del", "jkbr0"])
            .status();
        clean_rules();
    }
}

#[tokio::test]
#[ignore = "on-box: needs root and a machine for tests"]
async fn mail_fence_onbox() {
    let found = in_the_way();
    assert!(found.is_empty(), "not a free machine: {found:#?}");
    let _bridge = Bridge;
    run("ip link add jkbr0 type bridge");
    let (tap, ..) = slot_identity(OCTET);
    let tap = tap.as_str();

    // As a tenant's first: the mail VM must get a new TAP, not this one.
    let current = async |role| {
        setup_tap(tap, role, Kind::Current).await.unwrap();
        assert_eq!(tap_owner(tap), Some(jail_uid(role, tap).unwrap()));
    };
    current(VmRole::App).await;
    current(VmRole::Mail).await;
    assert!(up(tap).await);
    assert!(!assert_mail_fence(tap).await.unwrap(), "it stands as set");

    for (what, cmd, args) in [
        ("flushed", "iptables", "-w -t mangle -F JKMAILFW"),
        ("flushed", "iptables", "-w -t mangle -F JKMAILFWD"),
        ("unhooked", "iptables", "-w -t mangle -F INPUT"),
        ("passed by", "iptables", "-w -t mangle -I FORWARD -j ACCEPT"),
        ("flushed", "ebtables", "-t nat -F JKMAIL_L2"),
        ("unhooked", "ebtables", "-t nat -F PREROUTING"),
        ("let through", "ebtables", "-t nat -P JKMAIL_L2 ACCEPT"),
        ("others' dropped", "ebtables", "-t nat -P JKMAIL_L2 DROP"),
        (
            "let through",
            "iptables",
            "-w -t mangle -I JKMAILFW -j RETURN",
        ),
        ("let through", "ebtables", "-t nat -I JKMAIL_L2 -j RETURN"),
        (
            "let through",
            "ebtables",
            "-t nat -I JKMAIL_L2 ! -i tap9 -j ACCEPT",
        ),
    ] {
        let args: Vec<_> = args.split(' ').collect();
        run_cmd(cmd, &args).await.unwrap();
        assert!(assert_mail_fence(tap).await.unwrap(), "{what}: {args:?}");
        assert!(!assert_mail_fence(tap).await.unwrap(), "{what}: put back");
    }
    run_cmd(
        "iptables",
        &["-w", "-t", "mangle", "-D", "FORWARD", "-j", "ACCEPT"],
    )
    .await
    .unwrap();

    // Somebody else's rule before the jump: it goes first again, and the old one goes.
    run_cmd(
        "ebtables",
        &["-t", "nat", "-I", "PREROUTING", "-j", "CONTINUE"],
    )
    .await
    .unwrap();
    assert!(assert_mail_fence(tap).await.unwrap(), "passed by");
    let hooks = std::process::Command::new("ebtables")
        .args(["-t", "nat", "-L", "PREROUTING"])
        .output()
        .unwrap();
    let hooks = String::from_utf8(hooks.stdout).unwrap();
    assert_eq!(hooks.matches("JKMAIL_L2").count(), 1, "{hooks}");

    // The source guard's chain isn't part of it: without it the fence is still whole.
    let guard = ["-t", "filter", "-F", RUNTIME_SOURCE_GUARD_CHAIN];
    run_ebtables(&guard).await.unwrap();
    assert!(!assert_mail_fence(tap).await.unwrap());
    let l2 = std::process::Command::new("ebtables")
        .args(["-t", "nat", "-L", "JKMAIL_L2"])
        .output()
        .unwrap();
    let l2 = String::from_utf8(l2.stdout).unwrap();
    for pin in [
        "-s aa:fc:00:00:00:fa",
        "--ip-src 172.16.0.250",
        "--arp-ip-src 172.16.0.250",
        "--arp-mac-src aa:fc:00:00:00:fa",
    ] {
        assert!(l2.contains(pin), "{pin}: {l2}");
    }

    // The slot's next owner finds nothing of it.
    current(VmRole::App).await;
    assert!(assert_mail_fence(tap).await.is_err(), "not a mail VM's TAP");
    setup_tap(tap, VmRole::Db, Kind::Earlier).await.unwrap();
    assert_eq!(tap_owner(tap), Some(0));
    let out = |cmd: &str, args: &[&str]| {
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let l3 = out("iptables", &["-w", "-t", "mangle", "-S"]);
    assert!(!l3.contains("172.16.0.250"), "{l3}");
    let l2 = out("ebtables", &["-t", "nat", "-L"]);
    assert!(!l2.contains(tap), "{l2}");
    assert!(!std::path::Path::new("/run/jkbase-mail-slots/250").exists());
    teardown_mail_slot(tap).await.unwrap();
}
