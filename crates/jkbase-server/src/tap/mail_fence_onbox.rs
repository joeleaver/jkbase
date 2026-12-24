//! On-box: the mail fence against the real iptables and ebtables, whose listings the rest of the
//! tests only imitate. No VM; packets are for the test with one.
//!
//!   cargo test -p jkbase-server --no-run
//!   sudo <test-bin> --ignored --nocapture mail_fence_onbox
//!
//! Flushes `INPUT` of the host's `mangle` table and `PREROUTING` of ebtables' `nat`: only on a
//! machine for tests. Needs root and the runtime bridge `jkbr0`. Uses the slot 172.16.0.250, which must be free.

use super::*;

const OCTET: u8 = 250;

async fn up(tap: &str) -> bool {
    let flags = std::fs::read_to_string(format!("/sys/class/net/{tap}/flags")).unwrap();
    let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).unwrap();
    flags & 1 == 1
}

#[tokio::test]
#[ignore = "on-box: needs root and jkbr0"]
async fn mail_fence_onbox() {
    let (tap, ..) = slot_identity(OCTET);
    let tap = tap.as_str();
    assert!(
        !std::path::Path::new(&format!("/sys/class/net/{tap}")).exists(),
        "{tap} is in use"
    );

    // As a tenant's first: the mail VM must get a new TAP, not this one.
    setup_tap(tap, VmRole::App).await.unwrap();
    assert_eq!(tap_owner(tap), None);
    setup_tap(tap, VmRole::Mail).await.unwrap();
    assert_eq!(tap_owner(tap), Some(mail_uid(tap).unwrap()));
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

    // The slot's next owner finds nothing of it.
    setup_tap(tap, VmRole::App).await.unwrap();
    assert_eq!(tap_owner(tap), None);
    assert!(assert_mail_fence(tap).await.is_err(), "not a mail VM's TAP");
    let out = |cmd: &str, args: &[&str]| {
        let out = std::process::Command::new(cmd).args(args).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let l3 = out("iptables", &["-w", "-t", "mangle", "-S"]);
    assert!(!l3.contains("172.16.0.250"), "{l3}");
    let l2 = out("ebtables", &["-t", "nat", "-L"]);
    assert!(!l2.contains(tap), "{l2}");
    teardown_mail_slot(tap).await.unwrap();
}
