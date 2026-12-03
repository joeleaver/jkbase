//! `[l4.<name>]`: raw L4 (UDP/TCP) ingress ports — protocol resolution, validation and
//! the per-port tunables (idle timeout, amplification factor).

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// `[l4.<name>]` — one raw L4 (UDP/TCP) ingress port for the project. Mirrors the
/// `[database]` typed-section pattern: a `proto` resolver that fails closed on an unknown
/// value (a typo must abort the deploy, never silently open nothing). The tenant declares
/// ONLY what it legitimately owns — the loopback `guest_port` its service binds and the
/// `proto`; the PUBLIC `external_port` and the in-VM transit port are host-decided and
/// tenant-unforgeable [P0-L4-8]. See `docs/managed-l4-udp-ingress-design.md`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct L4PortConfig {
    /// Transport: `"udp"` or `"tcp"` (case-insensitive). Only `udp` is served in v1; a
    /// `tcp` value resolves but is rejected at preflight (the control plane is shared but
    /// the TCP data path is a follow-on). An unrecognised value is rejected (fail-closed,
    /// mirrors [`DatabaseConfig::engine`](super::DatabaseConfig::engine)).
    pub proto: String,
    /// The loopback port the tenant's service binds INSIDE the guest (e.g. `9987` for a
    /// voice server). The service binds `127.0.0.1:<guest_port>` ONLY — never eth0 — and the
    /// `jkbase-agent` land-forwards admitted datagrams to it [P0-L4-1]. REQUIRED: an L4 port
    /// with nothing to forward to is meaningless.
    pub guest_port: u16,
    /// Optional idle timeout (seconds): the flow is torn down + the VM becomes a hibernation
    /// candidate after this long with no traffic in EITHER direction (§3(d)). Clamped to
    /// `[15, 600]`; omitted → 60. Tune UP for an app whose legitimate silence gaps are long,
    /// DOWN for snappier scale-to-zero.
    #[serde(default)]
    pub idle_timeout: Option<u64>,
    /// Optional per-flow amplification clamp `k` (§3(c) axis 2). **Omitted → the clamp is OFF**
    /// (smarter-limiting arc / W-econ): the app replies freely — arbitrary asymmetric workloads
    /// (voice sync, game snapshot, broadcast) are supported by default, with third-party reflection
    /// bounded by the absolute per-source/-24/-project/global caps + the metered per-tenant egress
    /// budget. Set `amp_k = k` (`1..=3`, 3 = QUIC's anti-amplification number) to OPT IN to the
    /// byte-for-byte shaper on this specific port (the app then replies at most `k`× the client's
    /// bytes). `0` also means off.
    #[serde(default)]
    pub amp_k: Option<u8>,
}

/// Resolved L4 transport — the fail-closed boundary for `[l4.<name>].proto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L4Proto {
    Udp,
    Tcp,
}

impl L4Proto {
    /// Lowercase wire name (`"udp"`/`"tcp"`) — the value persisted in `PortAllocation` and
    /// used to key the host firewall/socket family.
    pub fn as_str(self) -> &'static str {
        match self {
            L4Proto::Udp => "udp",
            L4Proto::Tcp => "tcp",
        }
    }
}

impl L4PortConfig {
    /// Resolve the `proto` field. `udp`/`tcp` (case-insensitive) resolve; any other value
    /// is rejected at preflight so `proto = "udo"` fails the deploy instead of quietly
    /// opening no port (mirrors [`DatabaseConfig::engine`](super::DatabaseConfig::engine)).
    pub fn proto(&self) -> Result<L4Proto> {
        match self.proto.trim().to_ascii_lowercase().as_str() {
            "udp" => Ok(L4Proto::Udp),
            "tcp" => Ok(L4Proto::Tcp),
            other => anyhow::bail!("unknown L4 proto {other:?} (expected \"udp\" or \"tcp\")"),
        }
    }

    /// Validate an `[l4.<name>]` section at deploy preflight: resolve the proto (reject
    /// unknown), require a non-zero `guest_port`, and — in v1 — reject `tcp` (the control
    /// plane is shared but the TCP relay is not built; see
    /// `docs/managed-l4-udp-ingress-design.md` §3(e)). Fails closed so a typo or an
    /// unbuilt transport aborts the deploy rather than opening a dead public port.
    pub fn validate(&self, name: &str) -> Result<()> {
        let proto = self.proto()?;
        if self.guest_port == 0 {
            anyhow::bail!(
                "[l4.{name}]: `guest_port` must be a non-zero port the service binds on guest loopback"
            );
        }
        if proto == L4Proto::Tcp {
            anyhow::bail!(
                "[l4.{name}]: TCP L4 ingress is not supported yet (UDP only in v1); see docs/managed-l4-udp-ingress-design.md"
            );
        }
        Ok(())
    }

    /// Resolved idle timeout (seconds), clamped to `[Self::IDLE_FLOOR, Self::IDLE_CEIL]`;
    /// omitted → [`Self::IDLE_DEFAULT`]. A tuning knob, not a correctness gate — an
    /// out-of-range value is CLAMPED (not rejected), so a typo can't fail a deploy over a
    /// timeout.
    pub fn idle_timeout_secs(&self) -> u64 {
        self.idle_timeout
            .unwrap_or(Self::IDLE_DEFAULT)
            .clamp(Self::IDLE_FLOOR, Self::IDLE_CEIL)
    }

    /// Resolved egress:ingress ratio `k`. **`0` = the per-flow amplification clamp is DISABLED**
    /// (the default, smarter-limiting arc / W-econ): the app replies freely and third-party
    /// reflection is bounded by the absolute per-source/-24/-project/global caps + the metered
    /// per-tenant egress budget, not a per-packet ratio that breaks legit asymmetric workloads. An
    /// explicit `amp_k = k` (`1..=Self::AMP_K_CEIL`) OPTS IN to the byte-for-byte shaper on that
    /// port. Omitted (or `0`) → `0` (disabled); out-of-range high → the ceiling. Clamped, not
    /// rejected (see [`Self::idle_timeout_secs`]).
    pub fn amp_k(&self) -> u8 {
        self.amp_k.unwrap_or(0).min(Self::AMP_K_CEIL)
    }

    pub const IDLE_DEFAULT: u64 = 60;
    pub const IDLE_FLOOR: u64 = 15;
    pub const IDLE_CEIL: u64 = 600;
    /// 3 = QUIC's anti-amplification factor; the reflection ceiling a port may opt into.
    pub const AMP_K_CEIL: u8 = 3;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProjectConfig;

    #[test]
    fn l4_ports_parse_resolve_proto_and_fail_closed() {
        // A UDP port parses; the tenant declares ONLY proto + the loopback guest_port.
        let cfg: ProjectConfig = toml::from_str(
            "[project]\nname = \"ts\"\n[l4.teamspeak]\nproto = \"udp\"\nguest_port = 9987\n",
        )
        .unwrap();
        let l4 = &cfg.l4["teamspeak"];
        assert_eq!(l4.proto().unwrap(), L4Proto::Udp);
        assert_eq!(l4.guest_port, 9987);
        l4.validate("teamspeak").unwrap();

        // Proto is case-insensitive.
        let cfg: ProjectConfig =
            toml::from_str("[l4.v]\nproto = \"UDP\"\nguest_port = 5000\n").unwrap();
        assert_eq!(cfg.l4["v"].proto().unwrap(), L4Proto::Udp);

        // Unknown proto is rejected (a typo must fail the deploy, not open nothing).
        let cfg: ProjectConfig =
            toml::from_str("[l4.v]\nproto = \"udo\"\nguest_port = 5000\n").unwrap();
        assert!(cfg.l4["v"].proto().is_err());
        assert!(cfg.l4["v"].validate("v").is_err());

        // guest_port = 0 is rejected (nothing to forward to).
        let cfg: ProjectConfig =
            toml::from_str("[l4.v]\nproto = \"udp\"\nguest_port = 0\n").unwrap();
        assert!(cfg.l4["v"].validate("v").is_err());

        // TCP resolves but is rejected at preflight in v1 (data path is a follow-on).
        let cfg: ProjectConfig =
            toml::from_str("[l4.ft]\nproto = \"tcp\"\nguest_port = 30033\n").unwrap();
        assert_eq!(cfg.l4["ft"].proto().unwrap(), L4Proto::Tcp);
        assert!(cfg.l4["ft"].validate("ft").is_err());

        // No [l4.*] → empty map, no field required.
        let bare: ProjectConfig = toml::from_str("[project]\nname = \"x\"\n").unwrap();
        assert!(bare.l4.is_empty());

        // Multiple ports per project (composite-keyed downstream).
        let cfg: ProjectConfig = toml::from_str(
            "[l4.voice]\nproto = \"udp\"\nguest_port = 9987\n[l4.alt]\nproto = \"udp\"\nguest_port = 9988\n",
        )
        .unwrap();
        assert_eq!(cfg.l4.len(), 2);
    }

    #[test]
    fn l4_port_tunables_default_and_clamp() {
        // Omitted → defaults (idle 60; amp clamp OFF = 0, W-econ).
        let cfg: ProjectConfig =
            toml::from_str("[l4.v]\nproto = \"udp\"\nguest_port = 9987\n").unwrap();
        assert_eq!(cfg.l4["v"].idle_timeout_secs(), 60);
        assert_eq!(cfg.l4["v"].amp_k(), 0);

        // In-range values pass through.
        let cfg: ProjectConfig = toml::from_str(
            "[l4.v]\nproto = \"udp\"\nguest_port = 9987\nidle_timeout = 120\namp_k = 2\n",
        )
        .unwrap();
        assert_eq!(cfg.l4["v"].idle_timeout_secs(), 120);
        assert_eq!(cfg.l4["v"].amp_k(), 2);

        // Out-of-range is CLAMPED (not rejected): a tuning knob never fails a deploy.
        let cfg: ProjectConfig = toml::from_str(
            "[l4.lo]\nproto = \"udp\"\nguest_port = 1\nidle_timeout = 1\namp_k = 0\n[l4.hi]\nproto = \"udp\"\nguest_port = 2\nidle_timeout = 99999\namp_k = 250\n",
        )
        .unwrap();
        assert_eq!(cfg.l4["lo"].idle_timeout_secs(), 15); // floor
        assert_eq!(cfg.l4["lo"].amp_k(), 0); // 0 = clamp off (explicit opt-out)
        assert_eq!(cfg.l4["hi"].idle_timeout_secs(), 600); // ceiling
        assert_eq!(cfg.l4["hi"].amp_k(), 3); // ceiling (opt-in shaper, clamped)
        // Clamped tunables still validate (they're not correctness gates).
        cfg.l4["lo"].validate("lo").unwrap();
    }
}
