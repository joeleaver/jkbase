//! The app→DB in-guest leg's HOST gateway (P2 §7.6).
//!
//! A **dedicated** project's app runs in the app VM (`AppNoDb` — no co-located rhypedb); its DB
//! runs in the sibling DB VM. Direct app↔DB L2 is closed (bridge port-isolation drops VM↔VM), so
//! the app reaches its DB **host-mediated**: the app agent's in-guest loopback proxy
//! (`127.0.0.1:4200/4201`) dials this gateway on the bridge gateway IP (`172.16.0.1`), and we
//! splice through to the DB VM's agent `/_jkbase/db` — the SAME seam the external `:443` edge uses.
//!
//! ## Authentication = the guest's unforgeable SOURCE IP
//!
//! The L2 source-guard (`install_tap_source_guard`) pins `{ip,mac}↔TAP↔slot` and DROPs any frame
//! whose `--ip-src` isn't the slot's IP, so a guest can only EVER emit its own source IP. The
//! accepted socket's peer IP is therefore an **unspoofable project identity**: `peer_ip →
//! VmAllocation → project`. Cross-tenant reach is impossible by construction — project A cannot
//! present project B's source IP, so it can only ever reach its OWN DB VM.
//!
//! We present the project's **current** splice secret on the DB-agent upgrade ([R3]), from the host's
//! own store. It comes with the wake ([`DbReach`](jkbase_proxy::DbReach)), like the console's and the
//! edge's: a wake can be a deploy, which rotates it.
//!
//! ### Deviation from design §7.6 (for the adversarial review)
//!
//! §7.6 listed an app-presented splice secret as *defense-in-depth on top of* the source-IP
//! identity. We DROP it: it is redundant with the unforgeable source IP (any process in the
//! untrusted guest can read `_db_reach.json`, and every guest only ever reaches its OWN DB either
//! way), while it would add a rotation-drift failure mode (the secret rotates every deploy) AND a
//! guest-controlled parse *before* the splice. The source IP is the real, already-enforced
//! boundary; the gateway reads ZERO guest bytes before it authenticates and splices. The
//! host-held secret is still presented to the DB agent, so the loopback DB stays gated exactly as
//! before.
//!
//! ## Ordering (mirrors `db_ingress`, minus TLS/preamble/preauth)
//!
//! accept → global permit → `peer_ip → project` → `get_db_splice_secret` (None ⇒ no managed DB ⇒
//! drop) → `try_register` the relay (per-project cap enforced atomically, and the relay is visible
//! to drain/revocation for the whole setup window) → `wake` the DB VM → agent upgrade (present the
//! secret + the DB port) → splice. Registering under the BASE project keeps BOTH VMs warm while a
//! (possibly byte-silent subscription) relay is live — the idle loop reads the same `conn_count`.

use crate::vm_identity;
use jkbase_control::store::Store;
use jkbase_proxy::db_relay::DbRelayRegistry;
use jkbase_proxy::{DbWakeCallback, WakeError};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};

/// Total concurrent app→DB leg relays across all projects (host-wide ceiling). Generous — one
/// relay is a cheap spliced socket; the real per-project bound is the registry's per-project cap.
const GLOBAL_MAX: usize = 2048;
/// Per-project live-leg cap. A dedicated app can open many DB connections (an HTTP pool + N
/// subscriptions), but not unbounded — this bounds the fd/relay footprint of one project. The
/// source IP is the project, so this is also the per-source-IP concurrency bound. Kept well below
/// `GLOBAL_MAX` so no single project (source IP) can occupy the whole pool — an attacker needs
/// `GLOBAL_MAX/PER_PROJECT_MAX` distinct provisioned dedicated projects to exhaust the leg for
/// others (a per-TENANT leg budget is the tighter fix, tracked as a follow-up — the abuse is
/// bounded to the attacker's own paid projects and never touches external reach/console, which use
/// a separate pool).
const PER_PROJECT_MAX: usize = 64;
/// Per-source-IP accepted-connection rate (token bucket): steady tokens/sec + burst. The bridge
/// opens the gateway port to EVERY guest, and each accepted connection does a control-store read
/// (the alloc lookup) BEFORE it can be dropped as no-DB — so without a rate bound one guest could
/// flood the shared control store with lookups (a CPU/store DoS) using zero payload bytes. A legit
/// dedicated app opens few gateway connections (HTTP keep-alive reuses them; the native wire is
/// long-lived), so this is generous headroom that still throttles a flood to nothing.
const PER_IP_RATE_PER_SEC: f64 = 25.0;
const PER_IP_BURST: f64 = 50.0;

/// Per-source-IP token-bucket rate limiter for accepted gateway connections ([R2], see
/// `PER_IP_RATE_PER_SEC`). The bucket map is bounded by the number of distinct source IPs on the
/// host's `/24` island (≤253) — a guest can only ever present its own source-guard-pinned IP — so
/// it needs no pruning.
pub(crate) struct IpRateLimiter {
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
    rate_per_sec: f64,
    burst: f64,
}

impl IpRateLimiter {
    pub(crate) fn new(rate_per_sec: f64, burst: f64) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            rate_per_sec,
            burst,
        }
    }

    /// Consume one token for `ip`; `false` ⇒ over the rate → drop the connection cheaply, BEFORE
    /// any control-store read. `now` is injected so the bucket math is unit-testable.
    pub(crate) fn allow(&self, ip: IpAddr, now: Instant) -> bool {
        let mut m = self.buckets.lock().unwrap();
        let (tokens, last) = m.entry(ip).or_insert((self.burst, now));
        let refill = now.saturating_duration_since(*last).as_secs_f64() * self.rate_per_sec;
        *tokens = (*tokens + refill).min(self.burst);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}
/// App→DB relays are long-lived (a subscription is byte-silent yet must stay open); a DEAD peer is
/// reaped by TCP keepalive. `30d` ≈ "never" for the app-level idle watchdog, matching the edge.
const RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 24 * 3600);
/// Hard deadline on the post-auth backend leg (DB-VM wake + agent TCP connect + HTTP/1.1 upgrade),
/// so a stalled agent can't pin the global permit + gauge on an unbreakable await.
const CONNECT_DEADLINE: Duration = Duration::from_secs(30);
/// Synthetic akid for leg relays in the shared registry. Never a real DB key, so `cancel_key`
/// (external key revocation) never targets these; `cancel_project` / `cancel_all` still do.
const LEG_AKID: &str = "__app_db_leg__";

/// Everything a gateway connection needs, built once and shared (`Arc`) across both listeners.
struct Gateway {
    store: Store,
    wake: DbWakeCallback,
    registry: Arc<DbRelayRegistry>,
    /// This host's `host_id` — the gateway resolves `peer_ip → project` only among THIS host's
    /// allocations. IP allocation is per-host-island (`Store::allocate_vm` filters by host), so under
    /// HA (a shared control store) two hosts legitimately reuse the same `172.16.0.x`; without this
    /// filter the gateway could map a guest's IP to a DIFFERENT host's project → cross-tenant DB
    /// reach ([R3]). Single-host: the store is local so this is a no-op, but it makes the 1:1
    /// `peer_ip → project` map that the source-IP-only auth relies on correct by construction.
    host_id: String,
    /// Post-auth global relay ceiling.
    global: Arc<Semaphore>,
    /// Per-source-IP accepted-connection rate limiter ([R2]).
    rate: IpRateLimiter,
    /// TCP port the in-VM agent listens on (`:80`).
    backend_port: u16,
}

/// Bind both gateway ports on the bridge gateway IP and serve forever. Best-effort: a bind failure
/// (no bridge on a dev box, or a stale bind) disables ONLY the in-guest leg — external reach +
/// console still work — and is logged, never fatal. Bound to `172.16.0.1` specifically (NOT
/// `0.0.0.0`), so the gateway is off the public interface; `JKRUNFW` opens the two ports to the
/// bridge, and the per-connection source-IP auth does the rest.
pub async fn serve(
    store: Store,
    wake: DbWakeCallback,
    registry: Arc<DbRelayRegistry>,
    host_id: String,
) {
    use jkbase_common::config::{DB_GATEWAY_HTTP_PORT, DB_GATEWAY_IP, DB_GATEWAY_WIRE_PORT};
    serve_on(
        store,
        wake,
        registry,
        host_id,
        DB_GATEWAY_IP,
        DB_GATEWAY_HTTP_PORT,
        DB_GATEWAY_WIRE_PORT,
        80,
    )
    .await;
}

/// [`serve`] with the bind IP + ports + agent backend port injected — production pins the
/// well-known bridge gateway IP + `DB_GATEWAY_*` ports + `:80`; the on-box e2e binds `127.0.0.1`
/// on ephemeral ports against a point-to-point DB VM.
///
/// NB the bind IP is `172.16.0.1` (the bridge gateway), NOT loopback — so unlike the control API /
/// object store (`127.0.0.1`, which the kernel treats as martian on a physical NIC) it is not
/// automatically shielded from an off-bridge packet on a multi-homed host. The load-bearing
/// control is the source-IP auth below (an off-bridge / spoofed source matches no allocation →
/// drop); `setup-bridge.sh` additionally DROPs `! -i jkbr0 -d $GW_IP` to those ports as
/// defense-in-depth ([R1]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_on(
    store: Store,
    wake: DbWakeCallback,
    registry: Arc<DbRelayRegistry>,
    host_id: String,
    ip: &str,
    http_port: u16,
    wire_port: u16,
    backend_port: u16,
) {
    let gw = Arc::new(Gateway {
        store,
        wake,
        registry,
        host_id,
        global: Arc::new(Semaphore::new(GLOBAL_MAX)),
        rate: IpRateLimiter::new(PER_IP_RATE_PER_SEC, PER_IP_BURST),
        backend_port,
    });

    // Each listener maps to a fixed rhypedb loopback port on the DB VM (the header the agent
    // splices by): the wire port → 4201, the http port → 4200.
    let wire = accept_loop(gw.clone(), ip, wire_port, 4201);
    let http = accept_loop(gw.clone(), ip, http_port, 4200);
    tokio::join!(wire, http);
}

/// Accept loop for one gateway port. `db_port` is the rhypedb loopback port the DB-VM agent must
/// splice to (presented as `x-jkbase-db-port`).
async fn accept_loop(gw: Arc<Gateway>, ip: &str, port: u16, db_port: u16) {
    let listener = match TcpListener::bind((ip, port)).await {
        Ok(l) => l,
        Err(e) => {
            error!(error = %e, %ip, port, "app→DB gateway: bind failed — in-guest leg disabled");
            return;
        }
    };
    info!(%ip, port, db_port, "app→DB gateway listening");
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                // Back off so a transient accept errno (fd exhaustion) can't busy-spin.
                warn!(error = %e, port, "app→DB gateway: accept error");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let gw = gw.clone();
        tokio::spawn(async move {
            if let Err(reason) = gw.handle(stream, peer.ip(), db_port).await {
                debug!(peer = %peer.ip(), db_port, reason, "app→DB gateway connection dropped");
            }
        });
    }
}

impl Gateway {
    async fn handle(
        &self,
        guest: TcpStream,
        peer_ip: IpAddr,
        db_port: u16,
    ) -> Result<(), &'static str> {
        let _ = jkbase_wsproxy::set_relay_keepalive(&guest); // guest leg keepalive

        // [R2] Per-source-IP rate gate FIRST — before any control-store read — so a guest that
        // floods the bridge-open port can't drive unbounded alloc-table lookups (a store/CPU DoS).
        // Over the rate ⇒ drop cheaply, having touched no backend and no store.
        if !self.rate.allow(peer_ip, Instant::now()) {
            return Err("per-ip rate limit");
        }

        // Bound total in-flight relays BEFORE any project work — a cheap global gate.
        let _global = self
            .global
            .clone()
            .try_acquire_owned()
            .map_err(|_| "global gateway cap reached")?;

        // [AUTH] peer_ip → project. The L2 source-guard makes the source IP unforgeable, so this
        // is a sound project identity. An app VM's alloc carries the BASE project id, which is what
        // `get_db_splice_secret` / `wake` expect. No match (e.g. an alloc churn window) ⇒ drop.
        let project_id = self
            .project_for_ip(peer_ip)
            .ok_or("source ip maps to no allocation")?;

        if !dials_db(vm_identity::split_vm_id(&project_id).1) {
            return Err("no managed database for this project");
        }

        // No managed DB for this project ⇒ nothing to reach ⇒ drop (fail-closed). Also fences a
        // non-DB project's guest that dials the (bridge-wide-open) gateway.
        self.store
            .get_db_splice_secret(&project_id)
            .map_err(|_| "splice secret lookup failed")?
            .ok_or("no managed database for this project")?;

        // Reserve the relay slot NOW — BEFORE the wake `.await` — so (a) the per-project cap can't
        // be TOCTOU'd by concurrent connects and (b) the relay is visible to cancel_project /
        // cancel_all for the whole setup window. Registered under the BASE project with no tenant
        // (the app→DB leg is internal — it must NOT be refused by the external-reach warm-VM
        // quota; the app VM is already warm and its DB VM being warm is inherent to the tier) and a
        // synthetic akid. `conn_count(base) > 0` then keeps BOTH the app VM and the `{base}.db` VM
        // out of idle hibernation while a (possibly byte-silent subscription) relay is live.
        let (guard, cancel) = self
            .registry
            .try_register(&project_id, None, LEG_AKID, PER_PROJECT_MAX, 0, 0)
            .map_err(|_| "per-project db leg cap reached")?;

        // [R7] AUTH BEFORE WAKE — a woken VM is real cost. Selectable on `cancel` so a project
        // delete mid-wake aborts instead of waiting out a full restore. `wake` resolves the reach
        // target (the `.db` VM for a dedicated project) and boots it.
        let db = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled during wake"),
            woke = (self.wake)(project_id.clone()) => match woke {
                Ok(db) => db,
                Err(WakeError::OverQuota(_)) => return Err("over quota"),
                Err(WakeError::Unavailable(_)) => return Err("unavailable"),
                Err(WakeError::RateLimited(_)) => return Err("rate limited"),
                Err(WakeError::Gone(_)) => return Err("gone"),
            },
        };

        // Connect the DB-VM agent backend leg, presenting the host-held splice secret ([R3]) + the
        // target rhypedb port. Bounded by a deadline AND selectable on `cancel`.
        let backend = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled during agent connect"),
            res = tokio::time::timeout(
                CONNECT_DEADLINE,
                self.connect_agent(&db.vm_ip, &db.splice_secret, db_port),
            ) => match res {
                Ok(Ok(b)) => b,
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err("agent connect timeout"),
            },
        };

        // Splice until EOF / idle / cancel.
        jkbase_wsproxy::relay_bidirectional_hooked(
            guest,
            backend,
            RELAY_IDLE_TIMEOUT,
            jkbase_wsproxy::RelayHooks {
                cancel: Some(cancel),
                on_activity: None,
            },
        )
        .await;

        drop(guard); // gauge-- exactly when the relay ends
        drop(_global);
        Ok(())
    }

    fn project_for_ip(&self, peer_ip: IpAddr) -> Option<String> {
        project_for_peer(&self.store, peer_ip, &self.host_id)
    }

    /// HTTP/1.1 `Upgrade` to `<vm_ip>:80/_jkbase/db` presenting the splice secret + the rhypedb
    /// loopback port; on `101` reclaim the raw upgraded stream. Mirrors the edge's
    /// `db_ingress::connect_agent`, adding the host-set `x-jkbase-db-port`. The DB stays
    /// loopback-only inside the DB VM — its agent is the sole mediator.
    async fn connect_agent(
        &self,
        vm_ip: &str,
        splice_secret: &str,
        db_port: u16,
    ) -> Result<hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>, &'static str> {
        use http_body_util::Full;
        use hyper::body::Bytes;
        let stream = TcpStream::connect((vm_ip, self.backend_port))
            .await
            .map_err(|_| "agent connect")?;
        let _ = jkbase_wsproxy::set_relay_keepalive(&stream);
        let io = hyper_util::rt::TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|_| "agent handshake")?;
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let req = hyper::Request::builder()
            .method("GET")
            .uri("/_jkbase/db")
            .header("host", vm_ip)
            .header("connection", "upgrade")
            .header("upgrade", "jkbase-db")
            .header("x-jkbase-db-secret", splice_secret)
            .header("x-jkbase-db-port", db_port.to_string())
            .body(Full::<Bytes>::new(Bytes::new()))
            .map_err(|_| "agent req build")?;
        let mut resp = sender.send_request(req).await.map_err(|_| "agent send")?;
        if resp.status() != hyper::StatusCode::SWITCHING_PROTOCOLS {
            // 404 ⇒ the agent has no/mismatched secret (fail-closed); 400 ⇒ bad db port.
            warn!(status = %resp.status(), "app→DB gateway: agent refused db splice upgrade");
            return Err("agent no 101");
        }
        let upgraded = hyper::upgrade::on(&mut resp)
            .await
            .map_err(|_| "agent upgrade")?;
        Ok(hyper_util::rt::TokioIo::new(upgraded))
    }
}

/// Whether a guest of this role may dial the project's managed DB here. The DB VM is the one dialed.
fn dials_db(role: vm_identity::VmRole) -> bool {
    match role {
        vm_identity::VmRole::App => true,
        vm_identity::VmRole::Db | vm_identity::VmRole::Mail => false,
    }
}

/// The source-IP identity (the per-TAP source guard makes it unforgeable), shared with the mail
/// edge's gateway submission (M3) and the DNS forwarder: one definition in the control store.
pub(crate) use jkbase_control::store::project_for_ip_in;

/// The project owning `peer_ip`, per the (source-guard-pinned) allocation table: the SOLE
/// allocation on this host claiming it, so an address two rows claim reaches no project's splice
/// secret. `O(n)` over the VM allocations — fine per-connection (a small table; the tenant's HTTP
/// client keeps the connection alive, and the native wire is one long-lived connection).
fn project_for_peer(store: &Store, peer_ip: IpAddr, host_id: &str) -> Option<String> {
    project_for_ip_in(&store.list_vm_allocations().ok()?, peer_ip, host_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::VmAllocation;

    #[test]
    fn only_the_app_dials_the_db() {
        for (vm, dials) in [("foo", true), ("foo.db", false)] {
            assert_eq!(dials_db(vm_identity::split_vm_id(vm).1), dials, "{vm}");
        }
    }

    fn alloc(project_id: &str, ip: &str) -> VmAllocation {
        alloc_on(project_id, ip, "")
    }
    fn alloc_on(project_id: &str, ip: &str, host_id: &str) -> VmAllocation {
        VmAllocation {
            project_id: project_id.to_string(),
            ip: ip.to_string(),
            tap_device: "tap0".to_string(),
            mac: "AA:FC:00:00:00:02".to_string(),
            host_id: host_id.to_string(),
            placement_epoch: 0,
            held_since: None,
        }
    }

    #[test]
    fn project_for_ip_exact_match_only() {
        let allocs = vec![
            alloc("foo", "172.16.0.2"),
            alloc("bar", "172.16.0.3"),
            // A dedicated project's DB VM alloc carries the `.db` id — present but only ever
            // matched by the DB VM's own (non-proxying) source IP.
            alloc("foo.db", "172.16.0.4"),
        ];

        // The app VM's source IP resolves to the BASE project id.
        assert_eq!(
            project_for_ip_in(&allocs, "172.16.0.2".parse().unwrap(), "h").as_deref(),
            Some("foo")
        );
        assert_eq!(
            project_for_ip_in(&allocs, "172.16.0.3".parse().unwrap(), "h").as_deref(),
            Some("bar")
        );
        // The `.db` IP maps to `foo.db` (which has no splice secret of its own → the caller drops).
        assert_eq!(
            project_for_ip_in(&allocs, "172.16.0.4".parse().unwrap(), "h").as_deref(),
            Some("foo.db")
        );
        // An IP with no allocation (churn window / spoof attempt the source-guard already blocks)
        // maps to nothing → the caller drops the connection.
        assert_eq!(
            project_for_ip_in(&allocs, "172.16.0.9".parse().unwrap(), "h"),
            None
        );
        // No prefix/substring confusion: `172.16.0.2` must not match `172.16.0.20`-style entries.
        let allocs2 = vec![alloc("wide", "172.16.0.20")];
        assert_eq!(
            project_for_ip_in(&allocs2, "172.16.0.2".parse().unwrap(), "h"),
            None
        );
    }

    #[test]
    fn project_for_ip_filters_by_host_id() {
        // [R3] Under HA two hosts legitimately hold the SAME IP on their own islands. The gateway
        // on host Y must resolve its guest's IP to Y's project, NEVER X's foreign project.
        let allocs = vec![
            alloc_on("projX", "172.16.0.5", "hostX"),
            alloc_on("projY", "172.16.0.5", "hostY"),
        ];
        assert_eq!(
            project_for_ip_in(&allocs, "172.16.0.5".parse().unwrap(), "hostY").as_deref(),
            Some("projY"),
            "must pick THIS host's project, not the foreign host's colliding IP"
        );
        assert_eq!(
            project_for_ip_in(&allocs, "172.16.0.5".parse().unwrap(), "hostX").as_deref(),
            Some("projX")
        );
        // An empty host_id (single-node / pre-HA) always matches — the historical behavior.
        let legacy = vec![alloc_on("legacy", "172.16.0.6", "")];
        assert_eq!(
            project_for_ip_in(&legacy, "172.16.0.6".parse().unwrap(), "hostZ").as_deref(),
            Some("legacy")
        );
    }

    /// What the gateway hands a splice secret to: the sole allocation on this host claiming the
    /// source address. A stale row beside the live one (or any duplicate) must reach NO project's
    /// database, never whichever row sorts first.
    #[test]
    fn gateway_identity_refuses_an_address_two_allocations_claim() {
        let path = std::env::temp_dir().join(format!("jkdbgw-sole-{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).unwrap();
        for a in [
            alloc_on("victim", "172.16.0.2", "h"),
            alloc_on("attacker", "172.16.0.2", "h"),
            alloc_on("solo", "172.16.0.3", "h"),
            alloc_on("peer", "172.16.0.3", "elsewhere"),
        ] {
            store.save_vm_allocation(&a).unwrap();
        }
        let peer = |ip: &str| project_for_peer(&store, ip.parse().unwrap(), "h");
        assert_eq!(peer("172.16.0.2"), None, "a shared address names nobody");
        assert_eq!(peer("172.16.0.3").as_deref(), Some("solo"));
        assert_eq!(peer("172.16.0.4"), None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn ip_rate_limiter_throttles_a_flood_and_refills() {
        let lim = IpRateLimiter::new(10.0, 3.0); // 10/s steady, burst 3
        let ip: IpAddr = "172.16.0.7".parse().unwrap();
        let t0 = Instant::now();
        // Burst of 3 is admitted instantly; the 4th (same instant) is refused.
        assert!(lim.allow(ip, t0));
        assert!(lim.allow(ip, t0));
        assert!(lim.allow(ip, t0));
        assert!(!lim.allow(ip, t0), "burst exhausted → throttled");
        // After 1s, 10 tokens refill (capped at burst=3) → admits again.
        let t1 = t0 + Duration::from_secs(1);
        assert!(lim.allow(ip, t1));
        // A different source IP has its own bucket.
        let other: IpAddr = "172.16.0.8".parse().unwrap();
        assert!(lim.allow(other, t0));
    }

    /// A wake can be a deploy, which rotates the splice secret: the agent then knows only the new.
    #[tokio::test]
    async fn the_agent_is_shown_the_secret_of_after_the_wake() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        store
            .save_vm_allocation(&alloc("app", "127.0.0.1"))
            .unwrap();
        store.set_db_splice_secret("app", "before").unwrap();

        let agent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = agent.local_addr().unwrap().port();
        let shown = tokio::spawn(async move {
            let (mut s, _) = agent.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(s.read_u8().await.unwrap());
            }
            let refused = b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n";
            s.write_all(refused).await.unwrap();
            String::from_utf8(head).unwrap()
        });
        let deployed = store.clone();
        let wake: DbWakeCallback = Arc::new(move |project| {
            deployed.set_db_splice_secret(&project, "after").unwrap();
            let splice_secret = deployed.get_db_splice_secret(&project).unwrap().unwrap();
            Box::pin(async move {
                Ok(jkbase_proxy::DbReach {
                    vm_ip: "127.0.0.1".to_string(),
                    splice_secret,
                })
            })
        });
        let gw = Gateway {
            store,
            wake,
            registry: DbRelayRegistry::new(),
            host_id: String::new(),
            global: Arc::new(Semaphore::new(1)),
            rate: IpRateLimiter::new(PER_IP_RATE_PER_SEC, PER_IP_BURST),
            backend_port,
        };
        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _app = TcpStream::connect(front.local_addr().unwrap())
            .await
            .unwrap();
        let (guest, peer) = front.accept().await.unwrap();
        assert_eq!(gw.handle(guest, peer.ip(), 4200).await, Err("agent no 101"));
        let shown = shown.await.unwrap();
        assert!(shown.contains("x-jkbase-db-secret: after\r\n"), "{shown}");
    }
}
