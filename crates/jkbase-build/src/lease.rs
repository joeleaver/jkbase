//! A build VM's network lease — one TAP slot on the build bridge, plus, for a dockerfile build,
//! the per-source grant to the public-any proxy — and the seal that takes the VM offline.
//!
//! The lease ends at whichever comes first: the seal (the TAP is verifiably gone, so the slot
//! and the grant are of no further use to the VM) or the VM's exit. Returning it at the seal
//! matters once builds can run an hour offline (design §5): a sealed VM must not hold one of
//! the pool's slots, nor a grant that outlives the network window it was for.

use super::net::BuildNet;
use super::net_host::{NetHost, argv};
use anyhow::{Result, bail};
use jkbase_orch::build_vm::SealFn;
use std::net::IpAddr;
use std::sync::Arc;
use tracing::{debug, error};

/// A leased build-network slot (its TAP + guest IP/MAC); returned via [`BuildNet::release`].
pub struct NetLease {
    /// Back-reference for the `Drop` safety-net (return the slot, revoke the grant).
    pub(super) net: Arc<BuildNet>,
    pub(super) slot: u8,
    pub(super) tap: String,
    pub(super) guest_ip: String,
    /// `guest_ip` parsed: the key of this lease's grant in [`BuildNet::peers`].
    pub(super) peer_ip: IpAddr,
    pub(super) mac: String,
    /// Whether this lease was granted a per-source ACCEPT to the public-any
    /// (dockerfile) egress proxy port, so [`BuildNet::release`] revokes exactly
    /// what [`BuildNet::acquire`] installed.
    pub(super) any_egress: bool,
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
        // single-rule revoke. The proxy revoke is synchronous; its cancelled connections
        // may close a moment after the slot is pushed, which `acquire` covers by skipping
        // an IP with a connection still live.
        self.net.peers.revoke(self.peer_ip);
        let host = &self.net.host;
        if self.any_egress
            && let Some(any_port) = self.net.proxy_any_port
        {
            let spec = self.net.any_egress_rule(&self.guest_ip, any_port);
            for _ in 0..8 {
                // Bounded `-w 5`: Drop is blocking + uncancellable, so a contended
                // xtables lock must not pin this worker thread indefinitely.
                let mut args = argv(&["-w", "5", "-D", "JKBUILD"]);
                args.extend(spec.iter().cloned());
                if !host.run_blocking("iptables", args) {
                    break;
                }
            }
        }
        host.run_blocking("ip", argv(&["link", "delete", &self.tap]));
        for (program, args) in purge_ip(&self.guest_ip) {
            host.run_blocking(program, args);
        }
        if let Ok(mut slots) = self.net.free_slots.lock() {
            slots.push(self.slot);
        }
    }
}

impl BuildNet {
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
        // Never hand out an IP that still has an egress-proxy connection open from its last
        // holder (the `Drop` path returns the slot before its reset connections have closed):
        // that connection's retransmits would reach this lease's VM.
        let slot = {
            let mut slots = self.free_slots.lock().unwrap();
            let reusable = slots.iter().rposition(|&s| {
                self.slot_ip(s)
                    .parse::<IpAddr>()
                    .map_or(true, |ip| self.peers.live(ip) == 0)
            });
            match reusable {
                Some(i) => slots.remove(i),
                None => bail!("build network pool exhausted"),
            }
        };
        let tap = format!("jkbld{slot}");
        let guest_ip = self.slot_ip(slot);
        let Ok(peer_ip) = guest_ip.parse::<IpAddr>() else {
            self.free_slots.lock().unwrap().push(slot);
            bail!("build network: slot IP {guest_ip} is not an IP address");
        };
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
                    self.host.run("ip", argv(&["link", "delete", &tap])).await;
                    self.free_slots.lock().unwrap().push(slot);
                    return Err(e);
                }
                any_egress = true;
            }
        }
        // Last, once nothing can fail: the egress proxies serve this IP from now until release.
        self.peers.grant(peer_ip);
        Ok(NetLease {
            net: Arc::clone(self),
            slot,
            tap,
            guest_ip,
            peer_ip,
            mac,
            any_egress,
            released: false,
        })
    }

    /// Tear the leased TAP down (idempotent — the seal may already have deleted
    /// it), revoke any per-lease public-any egress grant, and return the slot. Marks
    /// the lease released so its `Drop` safety-net is a no-op.
    ///
    /// Before the slot goes back: the egress proxies stop serving the IP and reset its open
    /// connections, then — once the TAP is gone, so nothing more can arrive from the IP — every
    /// host socket and conntrack flow still tied to it is destroyed ([`purge_ip`]), so the next
    /// holder of this IP — possibly another tenant's build — inherits no flow of this one's.
    pub async fn release(&self, mut lease: NetLease) {
        self.peers.revoke(lease.peer_ip);
        if lease.any_egress
            && let Some(any_port) = self.proxy_any_port
        {
            let _fw = self.fw_lock.lock().await;
            self.clear_any_egress(&lease.guest_ip, any_port).await;
        }
        self.host.run("ip", argv(&["link", "delete", &lease.tap])).await;
        for (program, args) in purge_ip(&lease.guest_ip) {
            if !self.host.run(program, args).await {
                // conntrack also exits 1 when there was simply nothing to delete, or on a host
                // that doesn't track the bridge (JKBUILD matches no conntrack state). `ss -K`
                // exits 0 even where the kernel can't destroy sockets — the boot probe
                // ([`BuildNet::probe_socket_destroy`]) is what reports that.
                debug!(ip = %lease.guest_ip, %program, "IP purge deleted nothing or failed");
            }
        }
        self.free_slots.lock().unwrap().push(lease.slot);
        lease.released = true;
    }

    /// Check, once at boot, that this host can destroy sockets by peer (`ss -K`, which needs
    /// a kernel with CONFIG_INET_DIAG_DESTROY and CAP_NET_ADMIN). Without it the release-time
    /// purge can't close the windows only it covers (see [`purge_ip`]), so boot refuses build
    /// networking ([`super::net::gate_on_socket_destroy`]). `ss -K` exits 0 either way, so the
    /// probe proves it on a real loopback connection: it kills the accepted end, matched on both
    /// ports so no other socket is touched, and looks for the abort (ECONNABORTED) on it.
    pub async fn probe_socket_destroy(&self) -> bool {
        destroys_sockets(&*self.host).await
    }

    async fn setup_tap(&self, tap: &str) -> Result<()> {
        self.host.run("ip", argv(&["link", "delete", tap])).await; // clear any stale device
        let uid = self.uid.to_string();
        self.ip(&["tuntap", "add", "dev", tap, "mode", "tap", "user", &uid]).await?;
        self.ip(&["link", "set", tap, "master", &self.bridge]).await?;
        // Bridge port isolation: isolated ports cannot forward to each other at
        // L2 (only to the bridge/gateway), so concurrent tenants' build VMs are
        // mutually unreachable even though they share one bridge. This is what
        // actually blocks VM-to-VM lateral movement (the L3 FORWARD DROP never
        // sees intra-bridge frames).
        self.ip(&["link", "set", "dev", tap, "type", "bridge_slave", "isolated", "on"])
            .await?;
        // Belt-and-suspenders: drop IPv6 on the port (the guest also boots with
        // ipv6.disable=1), so there's no fe80:: path around the IPv4 firewall.
        let sysctl = format!("net.ipv6.conf.{tap}.disable_ipv6=1");
        self.host.run("sysctl", argv(&["-w", &sysctl])).await;
        self.ip(&["link", "set", tap, "up"]).await?;
        Ok(())
    }

    async fn ip(&self, args: &[&str]) -> Result<()> {
        if !self.host.run("ip", argv(args)).await {
            bail!("ip {args:?} failed");
        }
        Ok(())
    }
}

/// [`BuildNet::probe_socket_destroy`] of `host`.
pub(crate) async fn destroys_sockets(host: &dyn NetHost) -> bool {
    let destroyed = async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?;
        let lport = listener.local_addr().ok()?.port();
        let client = tokio::net::TcpStream::connect(("127.0.0.1", lport)).await.ok()?;
        let (server, _) = listener.accept().await.ok()?;
        let cport = client.local_addr().ok()?.port();
        let (sport, dport) = (format!(":{lport}"), format!(":{cport}"));
        let mut args = argv(&["-K", "-t", "src", "127.0.0.1", "and", "sport", "="]);
        args.extend(argv(&[&sport, "and", "dport", "=", &dport]));
        host.run("ss", args).await;
        Some(server.take_error().ok().flatten().is_some())
    };
    destroyed.await == Some(true)
}

/// The host commands that end everything still tied to a released guest IP, run after its TAP
/// is gone (so nothing new can arrive from it) and before its slot is reused:
///
/// - `ss -K dst <ip>` destroys (sock_diag SOCK_DESTROY) every host socket whose peer is `ip`.
///   The registry's revoke only reaches connections a proxy has accepted; this also gets the
///   two it can't see — a connection whose handshake completed but still sits in a proxy
///   listener's accept backlog (accepted later, it would be admitted under the NEXT holder's
///   grant: `accept` can't say when the handshake happened, so no grant epoch checked after it
///   could tell the two holders apart), and a proxy socket closed normally just before the
///   release, orphaned in the kernel with unacked data it would retransmit to the next holder.
///   A destroyed backlog connection is aborted in place; when the proxy later accepts it,
///   [`jkbase_egress::peers::PeerRegistry::admit`]'s `peer_addr()` fails (ENOTCONN) and the
///   connection is refused. An orphan is SOCK_DEAD, which `tcp_abort` handles by kernel: before
///   ~6.12 it skips the destroy but still purges the socket's write queue, so the unacked data
///   can no longer be retransmitted to the next holder; from ~6.12 the orphan is destroyed
///   outright. Destroying a socket sends at most an RST, which goes nowhere: the TAP is
///   already gone.
/// - `conntrack -D -s/-d <ip>` drops every tracked flow from or to `ip`.
pub(crate) fn purge_ip(ip: &str) -> [(&'static str, Vec<String>); 3] {
    [
        ("ss", argv(&["-K", "dst", ip])),
        ("conntrack", argv(&["-D", "-s", ip])),
        ("conntrack", argv(&["-D", "-d", ip])),
    ]
}

/// A lease the seal and the run's exit path share: whichever comes first returns it, exactly
/// once. After that, neither touches the slot again — in particular the exit path never
/// deletes `jkbld<N>` by name once the slot may belong to another build.
#[derive(Clone)]
pub(super) struct SharedLease(Arc<std::sync::Mutex<Option<NetLease>>>);

impl SharedLease {
    pub(super) fn new(lease: NetLease) -> Self {
        Self(Arc::new(std::sync::Mutex::new(Some(lease))))
    }

    /// Return the lease if it is still held (revoke its grant, delete its TAP, free the slot).
    /// A no-op once returned.
    pub(super) async fn release(&self) {
        let lease = self.0.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(lease) = lease {
            let net = Arc::clone(&lease.net);
            net.release(lease).await;
        }
    }

    /// Whether the lease has been returned (by the seal or [`SharedLease::release`]).
    #[cfg(test)]
    pub(super) fn is_released(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).is_none()
    }

    /// The host seal action: delete the build VM's TAP so its COMPILE phase is offline, then
    /// VERIFY it is gone. Host-enforced — the guest can't recreate a host TAP. A TAP that
    /// survives fails the seal, and with it the build (the VM is killed), rather than letting
    /// COMPILE run online; the lease then stays held until the exit path returns it.
    ///
    /// Once the TAP is verifiably gone the lease is returned right here. The VM has no network
    /// device left, so the slot is free for another build, and the public-any grant — reachable
    /// only through that TAP — is revoked at the end of the window it was granted for, not at
    /// the end of a possibly hour-long offline compile. The orchestrator calls this one action
    /// both when the guest signals fetch-complete and when it force-seals at `fetch_deadline`,
    /// so both paths release.
    pub(super) fn seal(&self) -> SealFn {
        let shared = self.clone();
        Box::new(move || {
            let shared = shared.clone();
            Box::pin(async move {
                let held = {
                    let g = shared.0.lock().unwrap_or_else(|p| p.into_inner());
                    g.as_ref().map(|l| (Arc::clone(&l.net), l.tap.clone()))
                };
                // Already returned: its TAP went with it, and the name may now be another
                // build's, so there is nothing of ours left to delete.
                let Some((net, tap)) = held else {
                    return Ok(());
                };
                net.host.run("ip", argv(&["link", "delete", &tap])).await;
                if net.host.link_exists(&tap) {
                    // The TAP name stays in the host log; the build error the tenant sees
                    // doesn't name host interfaces.
                    error!(tap = %tap, "build TAP still exists after `ip link delete`");
                    bail!("the build network could not be sealed");
                }
                shared.release().await;
                Ok(())
            })
        })
    }
}
