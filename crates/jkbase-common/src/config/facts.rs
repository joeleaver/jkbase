//! Host-authored facts baked into the per-VM metadata image (`_platform.json`,
//! `_db_reach.json`, `_l4.json`) — never `jkbase.toml`-derived, so a tenant cannot forge
//! them — plus the well-known host DB-gateway address they point at.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr};

/// Host-asserted platform egress facts, delivered to the in-VM agent via the per-VM
/// metadata image as `_platform.json` — a host-written region the tenant CANNOT author
/// (NEVER `jkbase.toml`-derived, P0-EGRESS-OWN-HOST-ASSERTED). The agent reads exactly
/// this to (a) recognize its OWN object-store host as Zone-1 OWN-stuff (allowed even under
/// sandbox), and (b) deny the platform's own public IP(s) as Zone-2 PLATFORM (the
/// control-plane / proxy / object-store ingress), defeating IP-literal + domain-fronting
/// to `api.{domain}` (P0-EGRESS-PLATFORM-BY-IP). Absent ⇒ the agent falls back to the
/// netfilter fence alone for Zone-2 and treats no host as OWN-storage (fail-closed:
/// stricter, never wider).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformEgress {
    /// The platform object-store host, e.g. `"storage.jkbase.app"`. A request to this
    /// EXACT host whose resolved IP is in `platform_ips` is OWN-stuff (Zone 1) — allowed
    /// regardless of the per-function policy, so it survives `egress = false`.
    #[serde(default)]
    pub storage_host: Option<String>,
    /// The platform's own public/uplink IP(s) — where api/proxy/object-store terminate.
    /// Any resolved destination IP in this set is Zone-2 PLATFORM (DENY) UNLESS the request
    /// host is `storage_host`. String form; the agent parses to `IpAddr` (a malformed entry
    /// is dropped, never silently treated as "allow"). Multi-homed hosts (e.g. OVH failover
    /// IPs) list every uplink global IP.
    #[serde(default)]
    pub platform_ips: Vec<String>,
}

impl PlatformEgress {
    /// Metadata-image filename. Host-written into the per-VM image; the agent's static
    /// server refuses to serve `_`-prefixed entries, so it never leaks to the public.
    pub const FILE: &'static str = "_platform.json";
}

/// Host-authored managed-DB reach-plane facts, baked into the per-VM metadata image
/// (`_db_reach.json`) for projects that declare a `[database]`. Written LAST into the
/// image (like [`PlatformEgress`]) so a tenant `jkbase.toml`/source file of the same
/// name can't forge it — it is genuinely host-authored and tenant-unforgeable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbReachFacts {
    /// The per-deploy host→agent splice secret. The edge presents it on the
    /// `/_jkbase/db` upgrade and the agent verifies it before splicing to the loopback
    /// DB ([R3]) — defense-in-depth so one isolation slip isn't a full DB compromise.
    #[serde(default)]
    pub splice_secret: String,
    /// The per-deploy rhypedb admin bearer (`RHYPEDB_ADMIN_TOKEN`). Host-minted, injected
    /// ONLY into the DB's own process env by the agent — it gates `/admin/*` (backup stream
    /// = full data exfil) on loopback:4200. It rides THIS reserved channel, never the
    /// tenant-influenced `_database.json` ([RB1]). Empty (old images / no managed DB) ⇒
    /// backups disabled, fail-closed, never a crash.
    #[serde(default)]
    pub admin_token: String,
    /// P2 dedicated tier: `true` ONLY on the APP VM's `_db_reach.json` when the project's DB runs
    /// in a sibling DB VM (`tier="dedicated"`). It tells the app agent to start the in-guest
    /// loopback proxy (`127.0.0.1:4200/4201`) that host-mediates to the DB VM, so tenant code
    /// reaches its DB on the SAME loopback ports as co-located — byte-for-byte unchanged. Never set
    /// on a co-located app image, and never on the DB VM's OWN image (it *is* the DB). Default
    /// `false` = co-located (or old images), so this is additive with zero migration.
    #[serde(default)]
    pub dedicated: bool,
    /// P4 data-plane authz: the project's PUBLIC JWKS (RFC 7517 `{"keys":[…]}`) minted from the
    /// jkbase-Auth signing store, as a JSON string. Baked ONLY when the project opts into
    /// `[database].rules`; the DB VM's agent writes it to the meta volume and points
    /// `RHYPEDB_AUTH_JWKS` at it so the engine verifies end-user JWTs offline (P0-DBA-2/3). PUBLIC
    /// keys only — no secret ever rides this channel (P0-AUTH-2 undisturbed). `None` ⇒ rules-off ⇒
    /// the engine is byte-unchanged. Only ever non-empty (an empty JWKS would make the engine
    /// refuse to start, so the host omits it rather than bake `{"keys":[]}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks: Option<String>,
}

impl DbReachFacts {
    /// Metadata-image filename. `_`-prefixed, so the agent's static server never serves it.
    pub const FILE: &'static str = "_db_reach.json";
}

/// Host-authored L4 (UDP/TCP) ingress facts, baked into the per-VM metadata image
/// (`_l4.json`) for a project that declares `[l4.*]`. Written LAST into the image (like
/// [`DbReachFacts`]) so a tenant file of the same name can't forge it — genuinely
/// host-authored and tenant-unforgeable [P0-L4-8]. Tells the in-VM agent which transit
/// port to listen on (`agent_udp_port`, host-dialed) and which guest loopback port to
/// land-forward each admitted datagram to. See `docs/managed-l4-udp-ingress-design.md`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct L4Facts {
    /// One entry per allocated `[l4.<name>]` port. Empty/absent (old images / no L4) ⇒ the
    /// agent starts no land-forward, fail-closed.
    #[serde(default)]
    pub ports: Vec<L4PortFact>,
    /// The per-VM host↔guest transit secret (`jkbl_…`) authenticating every L4 transit
    /// datagram (`l4_transit`). Minted host-side (sticky, control-store-backed) and baked
    /// LAST like the rest of this file, so it's tenant-unforgeable. Covers ALL the VM's L4
    /// ports (one agent, one key). Empty (old images) ⇒ the agent starts no land-forward
    /// (fail-closed). NOT the DB splice secret — L4 is minted independently of `[database]`.
    #[serde(default)]
    pub transit_secret: String,
}

/// One host-asserted L4 port binding the agent land-forwards. The PUBLIC `external_port`
/// is deliberately NOT here: the guest never needs it and must not learn another project's
/// public port. The agent only ever sees its own transit + loopback ports.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct L4PortFact {
    /// The `[l4.<name>]` key — for the agent's logs/metrics only.
    pub name: String,
    /// Transport wire name, `"udp"` | `"tcp"` (from [`L4Proto::as_str`](super::L4Proto::as_str)).
    pub proto: String,
    /// The in-VM transit port the agent listens on; the host dials `vm_ip:agent_udp_port`.
    pub agent_udp_port: u16,
    /// The guest loopback port the agent forwards admitted datagrams to
    /// (`127.0.0.1:guest_port`) — the port the tenant's service binds.
    pub guest_port: u16,
    /// The host's resolved per-port ESTABLISHED idle timeout (seconds,
    /// `L4PortConfig::idle_timeout_secs()`, clamped `[15, 600]`). The agent sizes its OWN flow-map
    /// idle reaper ABOVE this so it can never evict a flow the host still considers live — which
    /// would restart the reply pump's nonce counter into the host's high-water and blank the return
    /// leg on re-wake. `#[serde(default)]` ⇒ old images deserialize to `0`; the agent then falls
    /// back to the host ceiling (600s) so it stays fail-safe against any live host window.
    #[serde(default)]
    pub idle_timeout_secs: u64,
}

impl L4Facts {
    /// Metadata-image filename. `_`-prefixed, so the agent's static server never serves it.
    pub const FILE: &'static str = "_l4.json";
}

/// Well-known runtime-bridge gateway IP (host side of `jkbr0`). The app→DB leg's host gateway
/// (P2 §7.6) binds here; a dedicated app VM's agent dials it over eth0. Must match
/// `tools/setup-bridge.sh`'s `GW_IP` and the boot-time `gateway_ip`.
pub const DB_GATEWAY_IP: &str = "172.16.0.1";

/// The runtime bridge: where the VMs live (`tap::slot_identity`), the gateway among them.
pub const VM_BRIDGE: (Ipv4Addr, u8) = (Ipv4Addr::new(172, 16, 0, 0), 24);

/// Whether `ip` is a VM's on the runtime bridge, given that it is the peer of an accepted TCP
/// connection (never something a client wrote). The gateway is the host itself.
pub fn on_vm_bridge(ip: IpAddr) -> bool {
    // A listener on `[::]` reports an IPv4 peer as `::ffff:a.b.c.d`.
    let IpAddr::V4(ip) = ip.to_canonical() else {
        return false;
    };
    let (net, bits) = VM_BRIDGE;
    let mask = u32::MAX << (32 - bits);
    ip.to_bits() & mask == net.to_bits() && DB_GATEWAY_IP.parse::<Ipv4Addr>() != Ok(ip)
}

/// Host DB-gateway port that host-mediates the native rhypedb TCP wire: a dedicated app VM's
/// `127.0.0.1:4201` loopback proxy dials `172.16.0.1:DB_GATEWAY_WIRE_PORT`, the gateway
/// source-IP-authenticates + splices to the DB VM agent's `/_jkbase/db` → its `127.0.0.1:4201`.
/// Opened bridge-wide in `JKRUNFW` (setup-bridge.sh) — the gateway does the per-project auth.
pub const DB_GATEWAY_WIRE_PORT: u16 = 4231;
/// Host DB-gateway port that host-mediates the rhypedb HTTP plane (guest `127.0.0.1:4200` →
/// DB VM `127.0.0.1:4200`). Sibling of [`DB_GATEWAY_WIRE_PORT`]; see setup-bridge.sh `JKRUNFW`.
pub const DB_GATEWAY_HTTP_PORT: u16 = 4230;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_egress_round_trips_and_defaults_empty() {
        // Default (absent file shape) → no OWN host, empty deny-set: fail-closed (the agent
        // treats no host as OWN-storage and relies on the netfilter fence for Zone 2).
        let empty: PlatformEgress = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, PlatformEgress::default());
        assert!(empty.storage_host.is_none() && empty.platform_ips.is_empty());

        let p = PlatformEgress {
            storage_host: Some("storage.jkbase.app".into()),
            platform_ips: vec!["203.0.113.7".into(), "203.0.113.8".into()],
        };
        let j = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<PlatformEgress>(&j).unwrap(), p);
        assert_eq!(PlatformEgress::FILE, "_platform.json");
    }

    #[test]
    fn l4_facts_round_trip_and_default_empty() {
        // Absent/`{}` → no ports (fail-closed: the agent starts no land-forward).
        let empty: L4Facts = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, L4Facts::default());
        assert!(empty.ports.is_empty());
        assert_eq!(L4Facts::FILE, "_l4.json");

        let facts = L4Facts {
            ports: vec![L4PortFact {
                name: "voice".into(),
                proto: "udp".into(),
                agent_udp_port: 40000,
                guest_port: 9987,
                idle_timeout_secs: 120,
            }],
            transit_secret: "jkbl_secret".into(),
        };
        let json = serde_json::to_string(&facts).unwrap();
        // The public external_port must never ride the guest-facing channel.
        assert!(!json.contains("external_port"));
        assert_eq!(serde_json::from_str::<L4Facts>(&json).unwrap(), facts);
        // Old images (absent transit_secret) fail closed to empty, not an error.
        let legacy: L4Facts =
            serde_json::from_str(r#"{"ports":[]}"#).unwrap();
        assert!(legacy.transit_secret.is_empty());
        // Old images predating idle_timeout_secs deserialize it to 0 (the agent then falls back to
        // the host ceiling, W0.1), never an error.
        let legacy_port: L4Facts = serde_json::from_str(
            r#"{"ports":[{"name":"v","proto":"udp","agent_udp_port":40000,"guest_port":9987}],"transit_secret":"jkbl_x"}"#,
        )
        .unwrap();
        assert_eq!(legacy_port.ports[0].idle_timeout_secs, 0);
    }
}
