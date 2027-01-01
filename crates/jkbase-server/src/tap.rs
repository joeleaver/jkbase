//! Runtime VM networking on the host: per-VM TAP devices on the runtime bridge, the slot →
//! {IP, MAC} identity map, and the ebtables L2 source guard that pins each TAP to that identity so a
//! guest cannot spoof another tenant's address.

use crate::vm_identity::VmRole;
use crate::vm_launch::{Kind, is_mail_uid, jail_uid};
use anyhow::{Context, Result};
use tracing::info;

mod mail_fence;
#[cfg(test)]
mod mail_fence_onbox;
mod owners;
pub(crate) use owners::none_ownerless;
use owners::{tap_owner, wanted};

/// Bring up `tap_name` behind the fence for a VM of `role` that is started as `kind`. A TAP name is
/// reused by whichever VM gets its slot next, so this must (re)assert everything a role's fence
/// consists of, and whom the TAP belongs to ([`owners`]).
pub(crate) async fn setup_tap(tap_name: &str, role: VmRole, kind: Kind) -> Result<()> {
    // A test's VM has none, as that takes root.
    #[cfg(test)]
    if tap_name.starts_with(crate::vm_test_host::NO_TAP) {
        return Ok(());
    }
    let owner = wanted(tap_name, role, kind)?;
    match role {
        VmRole::App | VmRole::Db => {
            clear_of_mail(tap_name).await?;
            fence_as_tenant(tap_name, owner).await
        }
        VmRole::Mail => fence_as_mail(tap_name).await,
    }
}

/// The last octet of `tap`'s slot.
fn octet(tap: &str) -> Result<u8> {
    let (ip, _) = tap_identity(tap).with_context(|| format!("{tap:?} is no VM slot's TAP"))?;
    Ok(ip.rsplit('.').next().unwrap_or_default().parse()?)
}

/// What a mail VM left in this slot, removed before another role gets it. The TAP goes first, so
/// that a mail VM that should be gone and isn't is cut off before its fence falls.
async fn clear_of_mail(tap: &str) -> Result<()> {
    let was_mail = tap_owner(tap).is_some_and(is_mail_uid);
    if was_mail {
        teardown_tap(tap).await?;
    }
    mail_fence::take_down(octet(tap)?, was_mail)
        .await
        .context("clear the slot of a mail VM's fence")
}

/// Free the slot of a mail VM that is proven gone: its TAP, then its fence.
pub(crate) async fn teardown_mail_slot(tap: &str) -> Result<()> {
    teardown_tap(tap).await?;
    mail_fence::take_down(octet(tap)?, true).await
}

/// A tenant's fence and P0-MBX-1. The TAP is always a new one, made for the uid the slot's jailed
/// Firecracker runs as, and comes up only behind the whole fence.
async fn fence_as_mail(tap: &str) -> Result<()> {
    teardown_tap(tap).await?;
    make_tap(tap, jail_uid(VmRole::Mail, tap)?).await?;
    join_bridge(tap).await?;
    pin_source(tap).await?;
    assert_mail_fence(tap).await?;
    run_cmd("ip", &["link", "set", tap, "up"]).await
}

/// Make sure of the mail fence around `tap`, and that the TAP is the slot's mail VM's. `Ok(true)`
/// if something of the fence was missing.
pub(crate) async fn assert_mail_fence(tap: &str) -> Result<bool> {
    let (owner, uid) = (tap_owner(tap), jail_uid(VmRole::Mail, tap)?);
    anyhow::ensure!(
        owner == Some(uid),
        "{tap} belongs to {owner:?}, not to uid {uid}"
    );
    mail_fence::put_up(octet(tap)?).await
}

/// Make `tap`, which only `uid` and who may configure the network can open.
async fn make_tap(tap: &str, uid: u32) -> Result<()> {
    let uid = uid.to_string();
    let add = ["tuntap", "add", "dev", tap, "mode", "tap", "user", &uid];
    {
        let _making = owners::MAKING.lock().await;
        run_cmd("ip", &add).await?;
    }
    info!(%tap, %uid, "tap device created");
    Ok(())
}

/// The fence around any untrusted guest: isolated from every other port at L2, no IPv6, and pinned
/// to its own MAC and address. The TAP is made anew unless it is there and belongs to `owner`.
async fn fence_as_tenant(tap_name: &str, owner: u32) -> Result<()> {
    if tap_owner(tap_name) != Some(owner) {
        teardown_tap(tap_name).await?;
        make_tap(tap_name, owner).await?;
    }

    // (Re)assert master + isolation + IPv6-off UNCONDITIONALLY — not only on fresh
    // creation. A TAP that survives a restart/wake, or one created by an older binary
    // (pre-isolation), must be brought to the current security posture rather than left
    // at whatever it had; all of these are idempotent. Without this, every project
    // already running when this fix first deploys would stay un-isolated.
    join_bridge(tap_name).await?;
    run_cmd("ip", &["link", "set", tap_name, "up"]).await?;
    pin_source(tap_name).await
}

/// Make `tap_name` an isolated port of the runtime bridge, without IPv6.
async fn join_bridge(tap_name: &str) -> Result<()> {
    run_cmd("ip", &["link", "set", tap_name, "master", "jkbr0"]).await?;
    // Bridge port isolation: isolated ports cannot forward to each other at L2, so one
    // tenant's runtime VM can't reach another's at 172.16.0.x on the shared bridge (the
    // gateway/uplink — a non-isolated port — stays reachable, so egress is unaffected).
    // Fail-closed: if the kernel can't apply it, the deploy fails rather than running a
    // VM with cross-tenant L2 reachability. Port isolation blocks cross-tenant *reach*;
    // the ebtables L2 source-guard installed below closes *spoofing* (the other half).
    run_cmd(
        "ip",
        &[
            "link",
            "set",
            "dev",
            tap_name,
            "type",
            "bridge_slave",
            "isolated",
            "on",
        ],
    )
    .await?;
    // Disable IPv6 on the TAP so a guest can't pivot to metadata/host over v6 around the
    // IPv4-only bridge SSRF DROP (defense in depth — runtime guests also boot
    // ipv6.disable=1). Best-effort: the load-bearing guard is the guest-side disable.
    let _ = run_cmd(
        "sysctl",
        &["-w", &format!("net.ipv6.conf.{tap_name}.disable_ipv6=1")],
    )
    .await;
    Ok(())
}

/// Pin `tap_name` to its slot's MAC and address.
async fn pin_source(tap_name: &str) -> Result<()> {
    // L2 source-guard (anti IP/MAC spoof): pin this TAP to its deterministic {MAC, IPv4
    // src, ARP src}. Port isolation (above) blocks cross-tenant *reach*; this closes
    // *spoofing* — without it a hostile guest can emit frames bearing another project's
    // source IP, poisoning per-project egress attribution + the bandwidth meter (and any
    // future `-s`-scoped rule). Mirrors the build bridge's JKBUILD_SG. Fail-closed, to
    // match the port-isolation posture above. {ip,mac} derive from the TAP name via the
    // same deterministic octet map as allocate_vm, so nothing more is passed in.
    if let Some((ip, mac)) = tap_identity(tap_name) {
        install_tap_source_guard(tap_name, &ip, &mac)
            .await
            .context("install runtime L2 source-guard (is ebtables installed?)")?;
        pin_to_port(tap_name, &mac).await?;
    } else {
        anyhow::bail!(
            "tap {tap_name:?} is outside the tapN scheme — refusing to boot without its L2 source-guard"
        );
    }

    Ok(())
}

/// Pin a VM's `mac` to its bridge port. Like the source guard it needs no teardown: a slot's MAC is
/// always behind the same TAP, and the entry goes with the device. Idempotent.
async fn pin_to_port(tap_name: &str, mac: &str) -> Result<()> {
    let pin = ["fdb", "replace", mac, "dev", tap_name];
    run_cmd(
        "bridge",
        &[&pin[..], &["master", "static", "sticky"]].concat(),
    )
    .await
    .context("pin a VM's MAC to its bridge port")
}

/// Reassert [`pin_to_port`] for a VM that kept running while the server was replaced.
pub(crate) async fn pin_survivor(tap_name: &str) -> Result<()> {
    let (_, mac) = tap_identity(tap_name).context("a TAP outside the tapN scheme")?;
    pin_to_port(tap_name, &mac).await
}

/// Delete `tap_name`. `Ok` once it is gone (or never was): from then on nothing its guest sends
/// reaches the bridge, whatever its Firecracker does.
pub(crate) async fn teardown_tap(tap_name: &str) -> Result<()> {
    let exists = tokio::process::Command::new("ip")
        .args(["link", "show", tap_name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await?
        .success();

    if exists {
        run_cmd("ip", &["link", "delete", tap_name]).await?;
        info!(tap_name, "tap device removed");
    }

    Ok(())
}

pub(crate) async fn run_cmd(cmd: &str, args: &[&str]) -> Result<()> {
    let status = tokio::process::Command::new(cmd)
        .args(args)
        .status()
        .await?;
    if !status.success() {
        anyhow::bail!("{} {:?} failed with {}", cmd, args, status);
    }
    Ok(())
}

/// The ebtables (L2/bridge filter) chain holding the runtime per-TAP source-guard rules.
pub(crate) const RUNTIME_SOURCE_GUARD_CHAIN: &str = "JKRUN_SG";

/// The deterministic identity of a runtime VM slot, keyed by its last IP octet (2..=254).
/// `PlatformState::allocate_vm` and `tap_identity` BOTH go through this single formula, so
/// the L2 source-guard can never pin a different {ip,mac} than the VM was actually given.
pub(crate) fn slot_identity(octet: u8) -> (String, String, String) {
    (
        format!("tap{}", octet - 2),
        format!("172.16.0.{octet}"),
        format!("AA:FC:00:00:00:{octet:02X}"),
    )
}

/// Derive a runtime TAP's deterministic `(ipv4, mac)` from its name (the inverse of the
/// `slot_identity` map). Because that map is a bijection, a TAP's source-guard rules are
/// stable across project churn — so they need no teardown (a deleted TAP's rules match
/// nothing; a reused octet gets the identical {ip,mac}).
pub(crate) fn tap_identity(tap: &str) -> Option<(String, String)> {
    let n: u16 = tap.strip_prefix("tap")?.parse().ok()?;
    let octet = n.checked_add(2)?;
    if octet > 254 {
        return None;
    }
    let (_, ip, mac) = slot_identity(octet as u8);
    Some((ip, mac))
}

/// Serializes all runtime ebtables edits. The nf_tables ebtables backend does a whole-
/// ruleset read-modify-write per call, so concurrent project wakes (proxy-driven, routine)
/// clobber each other (verified: 20 concurrent `-A` → only 2 land; `--concurrent` does not
/// help). Held across the chain-ensure + per-TAP rule installs.
pub(crate) static RUNTIME_EBTABLES_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
    std::sync::OnceLock::new();

pub(crate) fn runtime_ebtables_lock() -> &'static tokio::sync::Mutex<()> {
    RUNTIME_EBTABLES_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Ensure the runtime source-guard chain exists and is hooked into the L2 INPUT (frames
/// to the gateway/host) + FORWARD (VM↔VM, already port-isolated — defense in depth) paths.
/// Do NOT flush: unlike the build guard (a static pool repopulated at startup), runtime
/// TAPs are pinned lazily in `setup_tap`, so flushing here would drop active TAPs' rules
/// until their next wake. Idempotent: `-N` ignores "exists", the hook is `-C`-guarded.
/// Rules match `-i tap*`, so build-bridge (`jkbld*`) frames fall straight through.
pub(crate) async fn ensure_runtime_source_guard_chain() -> Result<()> {
    let _ = run_ebtables(&["-t", "filter", "-N", RUNTIME_SOURCE_GUARD_CHAIN]).await;
    for hook in ["INPUT", "FORWARD"] {
        if !ebtables_ok(&[
            "-t",
            "filter",
            "--check",
            hook,
            "-j",
            RUNTIME_SOURCE_GUARD_CHAIN,
        ])
        .await
        {
            run_ebtables(&["-t", "filter", "-I", hook, "-j", RUNTIME_SOURCE_GUARD_CHAIN])
                .await
                .with_context(|| format!("hook runtime source-guard into ebtables {hook}"))?;
        }
    }
    Ok(())
}

/// Install the per-TAP L2 source-guard: DROP any frame on `tap` not bearing this slot's
/// source MAC / IPv4 source / ARP source, plus DROP 802.1Q VLAN-tagged frames outright (a
/// tagged frame's outer ethertype is 0x8100, so `-p IPv4`/`-p ARP` would skip the source
/// pins). Idempotent (`-C` before `-A`), so re-asserting a surviving TAP on wake is a
/// no-op. Mirrors `jkbase_build::ensure_source_guard` rule-for-rule.
pub(crate) async fn install_tap_source_guard(tap: &str, ip: &str, mac: &str) -> Result<()> {
    let _guard = runtime_ebtables_lock().lock().await;
    ensure_runtime_source_guard_chain().await?;
    let rules: [Vec<&str>; 4] = [
        vec!["-i", tap, "-p", "802_1Q", "-j", "DROP"],
        vec!["-i", tap, "!", "-s", mac, "-j", "DROP"],
        vec!["-i", tap, "-p", "IPv4", "!", "--ip-src", ip, "-j", "DROP"],
        vec![
            "-i",
            tap,
            "-p",
            "ARP",
            "!",
            "--arp-ip-src",
            ip,
            "-j",
            "DROP",
        ],
    ];
    for r in &rules {
        let mut check = vec!["-t", "filter", "--check", RUNTIME_SOURCE_GUARD_CHAIN];
        check.extend_from_slice(r);
        if !ebtables_ok(&check).await {
            let mut add = vec!["-t", "filter", "-A", RUNTIME_SOURCE_GUARD_CHAIN];
            add.extend_from_slice(r);
            run_ebtables(&add).await?;
        }
    }
    Ok(())
}

/// Run an ebtables command, erroring on failure (fail-closed). Distinct from the build
/// orchestrator's own copy so the runtime guard does not couple to that module.
pub(crate) async fn run_ebtables(args: &[&str]) -> Result<()> {
    let status = tokio::process::Command::new("ebtables")
        .args(args)
        .status()
        .await
        .context("spawn ebtables")?;
    if !status.success() {
        anyhow::bail!("ebtables {args:?} failed: {status}");
    }
    Ok(())
}

/// True iff the ebtables command succeeds — for `-C` existence checks; never errors.
pub(crate) async fn ebtables_ok(args: &[&str]) -> bool {
    tokio::process::Command::new("ebtables")
        .args(args)
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod source_guard_tests {
    use super::{slot_identity, tap_identity};

    #[test]
    fn tap_identity_inverts_slot_identity_over_all_octets() {
        // The two octet maps live ~1900 lines apart; this binds them so the source-guard
        // can never pin a different {ip,mac} than allocate_vm handed the VM.
        for octet in 2u8..=254 {
            let (tap, ip, mac) = slot_identity(octet);
            assert_eq!(
                tap_identity(&tap),
                Some((ip, mac)),
                "tap_identity must invert slot_identity for octet {octet}"
            );
        }
    }

    #[test]
    fn a_slot_has_an_octet() {
        assert_eq!(super::octet("tap5").unwrap(), 7);
        assert!(super::octet("eth0").is_err());
    }

    #[test]
    fn tap_identity_rejects_out_of_range_and_malformed() {
        assert_eq!(tap_identity("tap253"), None); // octet 255 > 254
        assert_eq!(tap_identity("eth0"), None);
        assert_eq!(tap_identity("tapX"), None);
        assert_eq!(tap_identity("tap"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bridge ports `mac` is pinned to.
    async fn pinned_to(mac: &str) -> Vec<String> {
        let out = tokio::process::Command::new("bridge")
            .args(["fdb", "show", "br", "jkbr0"])
            .output()
            .await
            .unwrap();
        let mut ports: Vec<_> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|l| l.starts_with(&mac.to_lowercase()))
            .filter(|l| l.contains("sticky") && l.contains("static"))
            .map(|l| l.split_whitespace().nth(2).unwrap().to_string())
            .collect();
        ports.dedup();
        ports
    }

    /// A VM's MAC is pinned to its own port when the fence goes up, when a TAP is used again or made
    /// anew, and when the server takes over a running VM. Boots nothing, but needs a network
    /// namespace of its own: `unshare -rn <test binary> --ignored a_mac_is_pinned_to_its_port`
    #[tokio::test]
    #[ignore = "changes the network: run under `unshare -rn`"]
    async fn a_mac_is_pinned_to_its_port() {
        run_cmd("ip", &["link", "add", "jkbr0", "type", "bridge"])
            .await
            .expect("a namespace of its own");
        let (_, mac) = tap_identity("tap0").unwrap();
        for tap in ["tap0", "tap1"] {
            setup_tap(tap, VmRole::App, Kind::Current).await.unwrap();
        }
        assert_eq!(pinned_to(&mac).await, ["tap0"]);
        setup_tap("tap0", VmRole::Db, Kind::Current).await.unwrap();
        assert_eq!(pinned_to(&mac).await, ["tap0"], "used again");

        let del = ["fdb", "del", &mac, "dev", "tap0", "master"];
        run_cmd("bridge", &del).await.unwrap();
        assert!(pinned_to(&mac).await.is_empty());
        pin_survivor("tap0").await.unwrap();
        assert_eq!(pinned_to(&mac).await, ["tap0"], "taken over");

        teardown_tap("tap0").await.unwrap();
        assert!(pinned_to(&mac).await.is_empty(), "it goes with the TAP");
        assert!(pin_survivor("tap0").await.is_err(), "no such TAP");
        assert!(pin_survivor("jktap0").await.is_err(), "no slot of ours");
        setup_tap("tap0", VmRole::App, Kind::Current).await.unwrap();
        assert_eq!(pinned_to(&mac).await, ["tap0"], "made anew");

        // Whose it is goes with the VM's kind.
        assert_eq!(tap_owner("tap0"), Some(210_002));
        setup_tap("tap0", VmRole::App, Kind::Earlier).await.unwrap();
        let own = Some(crate::vm_launch::earlier::known_ids().0);
        assert_eq!(tap_owner("tap0"), own);
        let of_nobody = ["tuntap", "add", "dev", "tap2", "mode", "tap"];
        run_cmd("ip", &of_nobody).await.unwrap();
        none_ownerless().await.unwrap();
        assert!(teardown_tap("tap2").await.is_ok() && tap_owner("tap0") == own);
    }
}
