//! Host→agent runtime-layer contract (`_layers.json`).
//!
//! The host builds a small per-project **metadata** ext4 image and bakes a
//! `_layers.json` into it that tells the in-guest agent how the project's block
//! devices are assigned for this boot:
//!
//!   * which device carries the (RW) data disk, if any, and
//!   * for each server, the ordered list of erofs **layer** devices to overlay.
//!
//! The agent NEVER hardcodes `/dev/vdX` letters — the host owns Firecracker drive
//! ordering, so the host owns this mapping. The layer order is the overlayfs
//! `lowerdir` order: **app first, base last** (`lowerdir=app:runtime:base`), so a
//! higher (tenant) layer shadows the shared platform layers below it.
//!
//! Device layout the host commits to (see `jkbase-orch::vm`): `vda` = agent base
//! rootfs, `vdb` = this metadata image, `vdc..` = the deduplicated erofs layer
//! blobs, then the data disk (drive id `data`) last. Because the host writes the
//! resolved device paths here, the agent is order-agnostic.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The on-metadata-image `_layers.json` document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeLayers {
    pub schema: u32,
    /// The RW data-disk block device (e.g. `"/dev/vdf"`), or `None` when the
    /// project declares no volumes / has no data disk.
    #[serde(default)]
    pub data_device: Option<String>,
    /// `server name` → its erofs overlay stack. Servers absent from this map have
    /// no layers (they should not exist — every built server is layered).
    #[serde(default)]
    pub servers: BTreeMap<String, ServerLayers>,
    /// `layer device path` → dm-verity parameters, for the layers the host built with
    /// an appended verity hash tree (the shared base + per-language runtime layers — a
    /// poisoned shared layer would hit every tenant, so those are integrity-enforced).
    /// A device ABSENT from this map carries no verity tree and is mounted directly: the
    /// per-tenant app layer (self-affecting; host-sha256-verified at attach) and any
    /// pre-verity deployment. Keyed by the same device strings used in `servers`.
    #[serde(default)]
    pub verity: BTreeMap<String, VerityParams>,
    /// The managed-database (RhypeDB) overlay stack, when the project declares
    /// `[database]`. The DB is NOT a tenant server — it has no per-tenant app layer
    /// and never appears in `servers`/`_routes.json` (reachable only over loopback by
    /// the project's own app). Its overlay is `lowerdir=rhypedb-runtime:base` (the
    /// shared rhypedb-server binary layer over the platform base); the agent runs it
    /// as a dedicated supervised process. `None` ⇒ no managed DB this deploy.
    #[serde(default)]
    pub database: Option<ServerLayers>,
    /// The mail server's overlay stack (`lowerdir=stalwart:base`), only in the image of a
    /// project's `.mail` VM, which has neither tenant servers nor a database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail: Option<ServerLayers>,
}

/// One server's overlay stack: erofs layer block devices in `lowerdir` order
/// (app first, base last).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerLayers {
    /// erofs layer block devices, highest (app) first, lowest (base) last.
    pub layers: Vec<String>,
}

/// dm-verity parameters for one layer blob, computed by the host at build time and
/// enforced by the in-guest agent (which activates a verity device over the block
/// device and mounts erofs from it — a tampered block returns EIO). The hash tree lives
/// at the end of the SAME content-addressed blob (`[ erofs data | hash tree ]`), so
/// `data_size` is both the erofs size and the tree's start offset.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerityParams {
    /// hex sha256 dm-verity root hash — the trust anchor the agent pins at activation.
    pub root_hash: String,
    /// hex salt the tree was built with. **Diagnostic only**: the agent does NOT pass it
    /// to `veritysetup open` — the salt lives in the on-blob verity superblock (covered by
    /// the pinned `root_hash`, so it can't be forged). Recorded for audit / re-format; not
    /// a consumer-enforced trust input.
    pub salt: String,
    /// erofs data size in bytes (4096-block-aligned) — where the hash tree begins. This IS
    /// load-bearing: the agent passes it as `--hash-offset`.
    pub data_size: u64,
}

impl RuntimeLayers {
    /// Contract version. **2** = the dm-verity era: a populated `verity` map MUST be
    /// honoured (its layers activated through dm-verity, not mounted raw). The agent
    /// refuses to mount layers from any image whose schema exceeds the version it knows,
    /// so a future format can never be silently down-graded to unverified mounts by an
    /// older-but-schema-aware agent (fail-closed). Bumped from 1 (pre-verity).
    pub const SCHEMA: u32 = 2;
    /// Filename the host writes into the metadata image and the agent reads.
    pub const FILE: &'static str = "_layers.json";

    pub fn new() -> Self {
        Self {
            schema: Self::SCHEMA,
            data_device: None,
            servers: BTreeMap::new(),
            verity: BTreeMap::new(),
            database: None,
            mail: None,
        }
    }
}

impl Default for RuntimeLayers {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let mut rl = RuntimeLayers::new();
        rl.data_device = Some("/dev/vdf".into());
        rl.servers.insert(
            "api".into(),
            ServerLayers {
                layers: vec!["/dev/vde".into(), "/dev/vdd".into(), "/dev/vdc".into()],
            },
        );
        let json = serde_json::to_string(&rl).unwrap();
        let back: RuntimeLayers = serde_json::from_str(&json).unwrap();
        assert_eq!(back.schema, RuntimeLayers::SCHEMA);
        assert_eq!(back.data_device.as_deref(), Some("/dev/vdf"));
        assert_eq!(
            back.servers["api"].layers,
            vec!["/dev/vde", "/dev/vdd", "/dev/vdc"]
        );
    }

    #[test]
    fn database_overlay_round_trips_and_defaults_none() {
        // Absent `database` ⇒ None (a project with no managed DB).
        let rl: RuntimeLayers = serde_json::from_str(r#"{"schema":2,"servers":{}}"#).unwrap();
        assert!(rl.database.is_none());
        // Present ⇒ round-trips the rhypedb:base overlay device list.
        let mut rl = RuntimeLayers::new();
        rl.database = Some(ServerLayers {
            layers: vec!["/dev/vdd".into(), "/dev/vdc".into()],
        });
        let json = serde_json::to_string(&rl).unwrap();
        let back: RuntimeLayers = serde_json::from_str(&json).unwrap();
        assert_eq!(back.database.unwrap().layers, vec!["/dev/vdd", "/dev/vdc"]);
    }

    #[test]
    fn mail_overlay_round_trips_and_defaults_none() {
        let mut rl: RuntimeLayers = serde_json::from_str(r#"{"schema":2,"servers":{}}"#).unwrap();
        assert!(rl.mail.is_none());
        // Every other VM's image stays as it was.
        assert!(!serde_json::to_string(&rl).unwrap().contains("mail"));
        rl.mail = Some(ServerLayers {
            layers: vec!["/dev/vdd".into(), "/dev/vdc".into()],
        });
        let json = serde_json::to_string(&rl).unwrap();
        let back: RuntimeLayers = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mail.unwrap().layers, vec!["/dev/vdd", "/dev/vdc"]);
    }

    #[test]
    fn data_device_optional() {
        let rl: RuntimeLayers = serde_json::from_str(r#"{"schema":1,"servers":{}}"#).unwrap();
        assert!(rl.data_device.is_none());
        assert!(rl.servers.is_empty());
    }

    #[test]
    fn verity_map_round_trips_and_defaults_empty() {
        // Absent `verity` ⇒ empty map (backcompat with pre-verity metadata images).
        let rl: RuntimeLayers = serde_json::from_str(r#"{"schema":1,"servers":{}}"#).unwrap();
        assert!(rl.verity.is_empty());
        // Present ⇒ round-trips keyed by the layer device string.
        let mut rl = RuntimeLayers::new();
        rl.verity.insert(
            "/dev/vdc".into(),
            VerityParams {
                root_hash: "deadbeef".into(),
                salt: "cafe".into(),
                data_size: 8192,
            },
        );
        let json = serde_json::to_string(&rl).unwrap();
        let back: RuntimeLayers = serde_json::from_str(&json).unwrap();
        assert_eq!(back.verity["/dev/vdc"], rl.verity["/dev/vdc"]);
        assert_eq!(back.verity["/dev/vdc"].data_size, 8192);
    }
}
