//! The isolated per-build network: TAP slots on the build bridge, the firewall checks that
//! must hold before attacker-controlled code runs networked, the L2 source guard, and the
//! seal that takes a build VM offline for COMPILE. The public-any (dockerfile) egress grant
//! a lease may carry lives in [`super::dockerfile`].

use anyhow::{Context, Result, bail};
use jkbase_orch::build_vm::SealFn;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

/// Isolated per-build network: an IP/TAP slot pool on the build bridge. A build
/// VM can reach ONLY the egress proxy on the gateway (enforced host-side by the
/// firewall from `tools/setup-build-net.sh`); the proxy does the allowlist +
/// public-IP pinning. `None` in [`super::BuildDeps`] → offline (network-free) builds.
pub struct BuildNet {
    pub bridge: String,
    pub gateway: String,
    pub proxy_port: u16,
    /// The public-any egress proxy port (allowlist bypassed, SSRF pin retained),
    /// used only by `builder = "dockerfile"` builds. `None` (or equal to
    /// `proxy_port`) → dockerfile builds share the narrow allowlist proxy.
    pub proxy_any_port: Option<u16>,
    subnet_prefix: String,
    uid: u32,
    pool_size: u8,
    // std (not tokio) Mutex: the critical sections are tiny pop/push with no await,
    // and NetLease's Drop safety-net must return the slot synchronously.
    free_slots: std::sync::Mutex<Vec<u8>>,
    /// Serializes ALL JKBUILD mutations (install/clear of per-lease rules) within
    /// this process. Builds fan out concurrently (semaphore-bounded) and each touches
    /// iptables, so without this two acquires/releases could interleave their rule
    /// edits. Paired with `iptables -w` (which serializes against OTHER processes —
    /// e.g. the ExecStartPre firewall script — via the xtables lock), this makes the
    /// revoke path reliable rather than silently fail-open on lock contention.
    fw_lock: Mutex<()>,
}

/// A leased build-network slot (its TAP + guest IP/MAC); returned via [`BuildNet::release`].
pub struct NetLease {
    /// Back-reference for the `Drop` safety-net (return the slot, revoke the grant).
    net: Arc<BuildNet>,
    slot: u8,
    pub(super) tap: String,
    pub(super) guest_ip: String,
    pub(super) mac: String,
    /// Whether this lease was granted a per-source ACCEPT to the public-any
    /// (dockerfile) egress proxy port, so [`BuildNet::release`] revokes exactly
    /// what [`BuildNet::acquire`] installed.
    any_egress: bool,
    /// Set by the explicit async [`BuildNet::release`] so `Drop` doesn't double-clean.
    released: bool,
}

impl Drop for NetLease {
    fn drop(&mut self) {
        if self.released {
            return; // the explicit async release already cleaned up.
        }
        // Safety net: a panic or runtime cancellation skipped the explicit release.
        // Best-effort BLOCKING cleanup so a dropped build can't leak its slot
        // (pool-exhaustion DoS) or its :3129 grant. No fw_lock (can't .await in Drop);
        // each `iptables -w -D` is atomic under the xtables lock, enough for a
        // single-rule revoke.
        if self.any_egress
            && let Some(any_port) = self.net.proxy_any_port
        {
            let spec = self.net.any_egress_rule(&self.guest_ip, any_port);
            for _ in 0..8 {
                // Bounded `-w 5`: Drop is blocking + uncancellable, so a contended
                // xtables lock must not pin this worker thread indefinitely.
                let mut args = vec![
                    "-w".to_string(),
                    "5".to_string(),
                    "-D".to_string(),
                    "JKBUILD".to_string(),
                ];
                args.extend(spec.iter().cloned());
                let removed = std::process::Command::new("iptables")
                    .args(&args)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if !removed {
                    break;
                }
            }
        }
        let _ = std::process::Command::new("ip")
            .args(["link", "delete", &self.tap])
            .status();
        if let Ok(mut slots) = self.net.free_slots.lock() {
            slots.push(self.slot);
        }
    }
}

impl BuildNet {
    /// `pool_size` concurrent slots → guest IPs `<subnet>.2 ..= .(1+pool_size)`.
    pub fn new(
        bridge: String,
        gateway: String,
        proxy_port: u16,
        proxy_any_port: Option<u16>,
        uid: u32,
        pool_size: u8,
    ) -> Self {
        let subnet_prefix = {
            let mut parts: Vec<&str> = gateway.split('.').collect();
            parts.truncate(3);
            parts.join(".")
        };
        // A distinct port enables the public-any proxy; equal/absent disables it.
        let proxy_any_port = proxy_any_port.filter(|p| *p != proxy_port);
        // Reversed so pop() hands out ascending slot numbers.
        let free_slots: Vec<u8> = (1..=pool_size).rev().collect();
        Self {
            bridge,
            gateway,
            proxy_port,
            proxy_any_port,
            subnet_prefix,
            uid,
            pool_size,
            free_slots: std::sync::Mutex::new(free_slots),
            fw_lock: Mutex::new(()),
        }
    }

    pub fn proxy_url(&self) -> String {
        format!("http://{}:{}", self.gateway, self.proxy_port)
    }

    /// Lease a slot and bring up its TAP — owned by the build uid (so the jailed
    /// firecracker can open it) and mastered to the build bridge.
    ///
    /// `allow_any_egress` (dockerfile builds) grants THIS lease's guest IP — and
    /// only it — a per-source firewall rule to the public-any egress proxy. The
    /// firewall opens the public-any port to no one by default, so a hostile
    /// non-dockerfile build can't ignore its assigned narrow proxy and reach broad
    /// egress directly: the in-guest `jkbase.proxy=` boot-arg is only a hint, and
    /// the guest is untrusted, so the network layer is the real boundary.
    pub async fn acquire(self: &Arc<Self>, allow_any_egress: bool) -> Result<NetLease> {
        let slot = {
            let mut slots = self.free_slots.lock().unwrap();
            slots
                .pop()
                .ok_or_else(|| anyhow::anyhow!("build network pool exhausted"))?
        };
        let tap = format!("jkbld{slot}");
        let guest_ip = format!("{}.{}", self.subnet_prefix, slot as u16 + 1);
        let mac = format!("AA:FC:00:1F:00:{slot:02X}");
        if let Err(e) = self.setup_tap(&tap).await {
            self.free_slots.lock().unwrap().push(slot);
            return Err(e);
        }
        // Per-VM public-any scoping. Slots (hence guest IPs) are reused, so a
        // crashed dockerfile lease could leave a stale grant that a later
        // non-dockerfile lease on the same IP would inherit — always clear first,
        // then grant only for a dockerfile lease. A no-op when the public-any proxy
        // is unconfigured (`proxy_any_port` None), so non-activated boxes are
        // unchanged.
        let mut any_egress = false;
        if let Some(any_port) = self.proxy_any_port {
            let _fw = self.fw_lock.lock().await;
            self.clear_any_egress(&guest_ip, any_port).await;
            if allow_any_egress {
                if let Err(e) = self.install_any_egress(&guest_ip, any_port).await {
                    // Fail closed: roll back the TAP + slot rather than boot a VM
                    // that can't reach the proxy it was told to use.
                    let _ = run_ip(&["link", "delete", &tap]).await;
                    self.free_slots.lock().unwrap().push(slot);
                    return Err(e);
                }
                any_egress = true;
            }
        }
        Ok(NetLease {
            net: Arc::clone(self),
            slot,
            tap,
            guest_ip,
            mac,
            any_egress,
            released: false,
        })
    }

    /// Tear the leased TAP down (idempotent — the seal may already have deleted
    /// it), revoke any per-lease public-any egress grant, and return the slot. Marks
    /// the lease released so its `Drop` safety-net is a no-op.
    pub async fn release(&self, mut lease: NetLease) {
        if lease.any_egress
            && let Some(any_port) = self.proxy_any_port
        {
            let _fw = self.fw_lock.lock().await;
            self.clear_any_egress(&lease.guest_ip, any_port).await;
        }
        let _ = run_ip(&["link", "delete", &lease.tap]).await;
        self.free_slots.lock().unwrap().push(lease.slot);
        lease.released = true;
    }

    async fn setup_tap(&self, tap: &str) -> Result<()> {
        let _ = run_ip(&["link", "delete", tap]).await; // clear any stale device
        run_ip(&[
            "tuntap",
            "add",
            "dev",
            tap,
            "mode",
            "tap",
            "user",
            &self.uid.to_string(),
        ])
        .await?;
        run_ip(&["link", "set", tap, "master", &self.bridge]).await?;
        // Bridge port isolation: isolated ports cannot forward to each other at
        // L2 (only to the bridge/gateway), so concurrent tenants' build VMs are
        // mutually unreachable even though they share one bridge. This is what
        // actually blocks VM-to-VM lateral movement (the L3 FORWARD DROP never
        // sees intra-bridge frames).
        run_ip(&[
            "link",
            "set",
            "dev",
            tap,
            "type",
            "bridge_slave",
            "isolated",
            "on",
        ])
        .await?;
        // Belt-and-suspenders: drop IPv6 on the port (the guest also boots with
        // ipv6.disable=1), so there's no fe80:: path around the IPv4 firewall.
        let _ = tokio::process::Command::new("sysctl")
            .arg("-w")
            .arg(format!("net.ipv6.conf.{tap}.disable_ipv6=1"))
            .status()
            .await;
        run_ip(&["link", "set", tap, "up"]).await?;
        Ok(())
    }

    /// Verify the build bridge + firewall are provisioned (tools/setup-build-net.sh)
    /// before we ever launch a networked build VM — so attacker-controlled code is
    /// never run with the "reach only the proxy" isolation silently absent (e.g.
    /// after a reboot or an iptables flush). Errors listing what to run if not.
    pub async fn verify_firewall(&self) -> Result<()> {
        let bridge_up = tokio::process::Command::new("ip")
            .args(["link", "show", &self.bridge])
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        if !bridge_up {
            bail!(
                "build bridge {} missing — run `sudo tools/setup-build-net.sh`",
                self.bridge
            );
        }
        // FATAL: the isolation rules. Without these a build VM could reach the host
        // / other VMs / the internet — refuse to run builds at all.
        let input_hook = [
            "-w",
            "-C",
            "INPUT",
            "-i",
            self.bridge.as_str(),
            "-j",
            "JKBUILD",
        ];
        let fwd_drop = [
            "-w",
            "-C",
            "FORWARD",
            "-i",
            self.bridge.as_str(),
            "-j",
            "DROP",
        ];
        for check in [input_hook, fwd_drop] {
            let ok = tokio::process::Command::new("iptables")
                .args(check)
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                bail!(
                    "build firewall isolation rule missing ({check:?}) — run `sudo tools/setup-build-net.sh`"
                );
            }
        }
        // FATAL (only when the public-any proxy is configured): a *blanket*
        // (any-source) ACCEPT for the public-any port means EVERY build VM can reach
        // broad egress — exactly the hole the per-lease scoping closes. A lingering
        // old `setup-build-net.sh` that opens it to all sources would silently defeat
        // the isolation, so refuse to start if such a rule is present. (The per-lease
        // grants carry `-s <guest_ip>`, which `-C` without `-s` will NOT match, so
        // this only trips on a truly source-unrestricted rule.)
        if let Some(any) = self.proxy_any_port {
            let blanket = [
                "-w",
                "-C",
                "JKBUILD",
                "-p",
                "tcp",
                "-d",
                self.gateway.as_str(),
                "--dport",
                &any.to_string(),
                "-j",
                "ACCEPT",
            ];
            let present = tokio::process::Command::new("iptables")
                .args(blanket)
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false);
            if present {
                bail!(
                    "build firewall opens the public-any proxy port {any} to ALL build VMs \
                     (source-unrestricted ACCEPT in JKBUILD) — this defeats per-dockerfile-VM \
                     egress scoping. Re-sync + re-run `sudo tools/setup-build-net.sh` (it no \
                     longer adds a blanket rule for this port)."
                );
            }
        }
        // WARN-only: the narrow allowlist proxy ACCEPT is about FUNCTIONALITY (can a
        // build reach the egress proxy), not isolation — a missing one makes builds
        // fail at fetch (fail-safe), so surface it loudly but don't refuse to start
        // (and never outage the runtime over an iptables rule-form mismatch).
        let proxy_accept = [
            "-w",
            "-C",
            "JKBUILD",
            "-p",
            "tcp",
            "-d",
            self.gateway.as_str(),
            "--dport",
            &self.proxy_port.to_string(),
            "-j",
            "ACCEPT",
        ];
        let ok = tokio::process::Command::new("iptables")
            .args(proxy_accept)
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            warn!(
                gateway = %self.gateway, port = self.proxy_port,
                "build firewall: no ACCEPT rule for the egress proxy port — builds will get no egress; run `sudo tools/setup-build-net.sh`"
            );
        }
        Ok(())
    }

    /// Install the L2 source-guard that makes the per-lease `-s <ip>` :3129 grant
    /// un-spoofable. Build VMs share one bridge with the gateway, and bridge port
    /// isolation only blocks VM↔VM — a hostile guest can still emit frames toward the
    /// gateway bearing ANOTHER VM's source IP, which an iptables `-s` rule would
    /// honour (defeating per-dockerfile-VM scoping). ebtables sees the real L2 ingress
    /// TAP (no br_netfilter / physdev needed), so we pin each slot's TAP to its
    /// assigned source MAC + IPv4 source + ARP source: a frame on `jkbld<N>` not
    /// bearing slot N's identity is dropped before iptables ever sees it.
    ///
    /// Static per-slot (ebtables accepts rules for not-yet-created TAPs), so there is
    /// no per-build L2 churn. Idempotent (re-flushes + repopulates on each startup).
    /// No-op — and no ebtables dependency exercised — when the public-any proxy is
    /// unconfigured, so non-activated boxes are unchanged. FAIL-CLOSED when activated:
    /// running the per-VM :3129 scoping without this guard is the spoofable state, so
    /// refuse to start if it can't be installed.
    pub async fn ensure_source_guard(&self) -> Result<()> {
        if self.proxy_any_port.is_none() {
            return Ok(());
        }
        // (Re)create the chain empty for idempotency (ignore "already exists").
        let _ = run_ebtables(&["-t", "filter", "-N", SOURCE_GUARD_CHAIN]).await;
        run_ebtables(&["-t", "filter", "-F", SOURCE_GUARD_CHAIN])
            .await
            .context(
                "flush ebtables source-guard chain (is `ebtables` installed? it is \
                 required when --build-proxy-any-port is set)",
            )?;
        for slot in 1..=self.pool_size {
            let tap = format!("jkbld{slot}");
            let ip = format!("{}.{}", self.subnet_prefix, slot as u16 + 1);
            let mac = format!("AA:FC:00:1F:00:{slot:02X}");
            // DROP frames on this TAP not bearing slot N's source MAC / IPv4 src / ARP src.
            // First, DROP any 802.1Q VLAN-tagged frame outright: `-p IPv4`/`-p ARP` match
            // the OUTER ethertype, so a tagged frame (0x8100) would skip the IP/ARP source
            // pins. Build VMs have no VLAN use case, so this closes that bypass at the
            // source rather than relying on the host never decapsulating VLAN tags.
            run_ebtables(&[
                "-t",
                "filter",
                "-A",
                SOURCE_GUARD_CHAIN,
                "-i",
                tap.as_str(),
                "-p",
                "802_1Q",
                "-j",
                "DROP",
            ])
            .await?;
            run_ebtables(&[
                "-t",
                "filter",
                "-A",
                SOURCE_GUARD_CHAIN,
                "-i",
                tap.as_str(),
                "!",
                "-s",
                mac.as_str(),
                "-j",
                "DROP",
            ])
            .await?;
            run_ebtables(&[
                "-t",
                "filter",
                "-A",
                SOURCE_GUARD_CHAIN,
                "-i",
                tap.as_str(),
                "-p",
                "IPv4",
                "!",
                "--ip-src",
                ip.as_str(),
                "-j",
                "DROP",
            ])
            .await?;
            run_ebtables(&[
                "-t",
                "filter",
                "-A",
                SOURCE_GUARD_CHAIN,
                "-i",
                tap.as_str(),
                "-p",
                "ARP",
                "!",
                "--arp-ip-src",
                ip.as_str(),
                "-j",
                "DROP",
            ])
            .await?;
        }
        // Hook into the L2 INPUT (frames to the gateway/host) + FORWARD (VM↔VM, already
        // isolated — defense in depth) paths, once each. Rules match `-i jkbld*`, so
        // frames from the runtime bridge fall straight through with no effect.
        for hook in ["INPUT", "FORWARD"] {
            if !ebtables_ok(&["-t", "filter", "--check", hook, "-j", SOURCE_GUARD_CHAIN]).await {
                run_ebtables(&["-t", "filter", "-I", hook, "-j", SOURCE_GUARD_CHAIN])
                    .await
                    .with_context(|| format!("hook source-guard into ebtables {hook}"))?;
            }
        }
        info!(
            pool = self.pool_size,
            "build L2 source-guard installed (per-VM source IP/MAC pinning)"
        );
        Ok(())
    }
}

async fn run_ip(args: &[&str]) -> Result<()> {
    let status = tokio::process::Command::new("ip")
        .args(args)
        .status()
        .await?;
    if !status.success() {
        bail!("ip {args:?} failed: {status}");
    }
    Ok(())
}

/// The ebtables (L2/bridge filter) chain holding the per-VM source-guard rules.
const SOURCE_GUARD_CHAIN: &str = "JKBUILD_SG";

/// Run an ebtables command, erroring on failure. ebtables is only invoked by this
/// process (the firewall script stays iptables-only), so `fw_lock` / startup
/// single-threading already serialize edits — no `--concurrent` needed.
async fn run_ebtables(args: &[&str]) -> Result<()> {
    let status = tokio::process::Command::new("ebtables")
        .args(args)
        .status()
        .await
        .context("spawn ebtables")?;
    if !status.success() {
        bail!("ebtables {args:?} failed: {status}");
    }
    Ok(())
}

/// True iff the ebtables command succeeds — for `-C` existence checks; never errors.
async fn ebtables_ok(args: &[&str]) -> bool {
    tokio::process::Command::new("ebtables")
        .args(args)
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The host seal action: delete the build VM's TAP so its COMPILE phase is
/// offline, then VERIFY it is gone. Host-enforced — the guest can't recreate a host
/// TAP. A TAP that survives fails the seal, and with it the build (the VM is killed),
/// rather than letting COMPILE run online.
pub(super) fn make_seal(tap: String) -> SealFn {
    Box::new(move || {
        let tap = tap.clone();
        Box::pin(async move {
            let _ = tokio::process::Command::new("ip")
                .args(["link", "delete", &tap])
                .status()
                .await;
            if Path::new("/sys/class/net").join(&tap).exists() {
                // The TAP name stays in the host log; the build error the tenant sees
                // doesn't name host interfaces.
                error!(tap = %tap, "build TAP still exists after `ip link delete`");
                bail!("the build network could not be sealed");
            }
            Ok(())
        })
    })
}
