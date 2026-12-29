//! The isolated per-build network: the TAP slot pool on the build bridge, the firewall checks
//! that must hold before attacker-controlled code runs networked, and the L2 source guard. A
//! slot's lease and the seal live in [`super::lease`]; the public-any (dockerfile) egress grant
//! a lease may carry lives in [`super::dockerfile`].

use super::net_host::{NetHost, SystemNetHost};
use anyhow::{Context, Result, bail};
use jkbase_egress::peers::PeerRegistry;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// The build network a server runs its build VMs with, decided once at boot.
pub enum BuildNetwork {
    /// No `--build-net`: builds run network-free.
    Offline,
    /// The isolated build network, its firewall, source guard and socket purge verified.
    On(Arc<BuildNet>),
    /// `--build-net` was asked for but this host can't isolate it, so build networking is off
    /// and every build VM is refused — never run offline instead, which would only fail later
    /// and more obscurely. The reason is the OPERATOR's (host kernel config, what to fix): it
    /// goes to the server log, never to the tenant (see [`refused_build_vm`]).
    Refused(String),
}

impl BuildNetwork {
    /// The pool, when build networking is on.
    pub fn pool(&self) -> Option<&Arc<BuildNet>> {
        match self {
            Self::On(net) => Some(net),
            Self::Offline | Self::Refused(_) => None,
        }
    }
}

/// Why build networking is refused on a host whose kernel can't destroy sockets by peer.
pub const NO_SOCKET_DESTROY: &str = "build networking is disabled: this host can't destroy \
     sockets by peer (`ss -K` needs a kernel with CONFIG_INET_DIAG_DESTROY, and CAP_NET_ADMIN), \
     so a released build IP's queued or orphaned proxy connections could reach the next build \
     that leases it; rebuild the kernel with CONFIG_INET_DIAG_DESTROY=y and restart jkbase-server";

/// What a tenant sees when its build VM is refused because this host's build network was
/// refused at boot. Deliberately neutral: the cause is host kernel config and the fix is the
/// operator's, neither of which is the tenant's business (nor a host fingerprint to hand out).
pub const BUILDS_UNAVAILABLE: &str =
    "builds are temporarily unavailable on this host; contact the platform operator";

/// Refuse one build VM on a host whose build network was refused at boot: the operator's
/// `reason` goes to the server log, the tenant-visible error is [`BUILDS_UNAVAILABLE`].
pub(super) fn refused_build_vm(project_id: &str, target: &str, reason: &str) -> anyhow::Error {
    tracing::error!(project = %project_id, target = %target, reason = %reason,
                    "build VM refused: build networking is disabled on this host");
    anyhow::anyhow!(BUILDS_UNAVAILABLE)
}

/// Gate a verified pool on the boot socket-destroy probe ([`BuildNet::probe_socket_destroy`]).
/// FAIL-CLOSED, like the firewall and source-guard checks: without socket destroy the release
/// purge ([`super::lease`]) can't stop a released IP's not-yet-accepted or orphaned proxy
/// connection from carrying over to the slot's next holder — another, hostile tenant.
pub fn gate_on_socket_destroy(net: Arc<BuildNet>, socket_destroy: bool) -> BuildNetwork {
    if socket_destroy {
        BuildNetwork::On(net)
    } else {
        BuildNetwork::Refused(NO_SOCKET_DESTROY.to_string())
    }
}

/// Isolated per-build network: an IP/TAP slot pool on the build bridge. A build
/// VM can reach ONLY the egress proxy on the gateway (enforced host-side by the
/// firewall from `tools/setup-build-net.sh`); the proxy does the allowlist +
/// public-IP pinning. See [`BuildNetwork`] for how [`super::BuildDeps`] holds it.
pub struct BuildNet {
    pub bridge: String,
    pub gateway: String,
    pub proxy_port: u16,
    /// The public-any egress proxy port (allowlist bypassed, SSRF pin retained),
    /// used only by `builder = "dockerfile"` builds. `None` (or equal to
    /// `proxy_port`) → dockerfile builds share the narrow allowlist proxy.
    pub proxy_any_port: Option<u16>,
    pub(super) subnet_prefix: String,
    pub(super) uid: u32,
    pool_size: u8,
    // std (not tokio) Mutex: the critical sections are tiny pop/push with no await,
    // and NetLease's Drop safety-net must return the slot synchronously.
    pub(super) free_slots: std::sync::Mutex<Vec<u8>>,
    /// Serializes ALL JKBUILD mutations (install/clear of per-lease rules) within
    /// this process. Builds fan out concurrently (semaphore-bounded) and each touches
    /// iptables, so without this two acquires/releases could interleave their rule
    /// edits. Paired with `iptables -w` (which serializes against OTHER processes —
    /// e.g. the ExecStartPre firewall script — via the xtables lock), this makes the
    /// revoke path reliable rather than silently fail-open on lock contention.
    pub(super) fw_lock: Mutex<()>,
    /// Runs the lease lifecycle's host commands (TAP setup/teardown, the public-any grant).
    pub(super) host: Arc<dyn NetHost>,
    /// The peers the egress proxies serve — the SAME registry their `EgressConfig` carries. A
    /// lease grants its guest IP here and revokes it (resetting the IP's proxy connections)
    /// before the slot can be reused; the pool skips an IP with a connection still open.
    pub(super) peers: Arc<PeerRegistry>,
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
        peers: Arc<PeerRegistry>,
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
            host: Arc::new(SystemNetHost),
            peers,
        }
    }

    /// This pool over a given host — tests substitute a fake one for the real tools.
    #[cfg(test)]
    pub(super) fn with_host(mut self, host: Arc<dyn NetHost>) -> Self {
        self.host = host;
        self
    }

    /// The peer registry to hand the egress proxies this pool fronts
    /// ([`jkbase_egress::EgressConfig::with_peers`]).
    pub fn peers(&self) -> Arc<PeerRegistry> {
        Arc::clone(&self.peers)
    }

    /// Slot N's guest IP (`<subnet>.N+1`).
    pub(super) fn slot_ip(&self, slot: u8) -> String {
        format!("{}.{}", self.subnet_prefix, slot as u16 + 1)
    }

    pub fn proxy_url(&self) -> String {
        format!("http://{}:{}", self.gateway, self.proxy_port)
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
            let ip = self.slot_ip(slot);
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
