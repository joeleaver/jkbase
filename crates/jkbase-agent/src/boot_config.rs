//! Loaders for the host-authored facts baked into the read-only metadata image (`_layers.json`,
//! `_platform.json`, `_db_reach.json`, `_l4.json`). Each is tenant-unforgeable (written last by the
//! host over anything a tenant smuggled into its tree) and fails closed to safe defaults.

use jkbase_common::layers::RuntimeLayers;
use std::path::Path;

/// Read the host-written `_layers.json` from the metadata image, if present.
/// Absent ⇒ a legacy flat content image (chroot servers; no erofs layers).
pub(crate) fn load_runtime_layers(serve_dir: &Path) -> Option<RuntimeLayers> {
    let path = serve_dir.join(RuntimeLayers::FILE);
    let content = std::fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<RuntimeLayers>(&content) {
        Ok(rl) => Some(rl),
        Err(e) => {
            eprintln!("failed to parse {}: {e}", path.display());
            None
        }
    }
}

/// Read the host-written `_platform.json` (the host-asserted egress facts) from the
/// metadata image. Absent/malformed ⇒ fail-closed defaults (no OWN-storage host, empty
/// deny-set): stricter, never wider — the agent then leans on the netfilter fence for
/// Zone 2 and treats no host as OWN-storage.
pub(crate) fn load_platform_egress(serve_dir: &Path) -> jkbase_common::config::PlatformEgress {
    let path = serve_dir.join(jkbase_common::config::PlatformEgress::FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            eprintln!(
                "failed to parse {}: {e}; using fail-closed egress defaults",
                path.display()
            );
            Default::default()
        }),
        Err(_) => Default::default(),
    }
}

/// Read the host-written `_db_reach.json` reach-plane facts ([R3]/[RB1]) from the metadata
/// image. Absent/malformed ⇒ default (all-empty), so the splice/backup endpoints stay
/// unreachable and the admin token stays unset — fail-closed, never open.
pub(crate) fn load_db_reach_facts(serve_dir: &Path) -> jkbase_common::config::DbReachFacts {
    let path = serve_dir.join(jkbase_common::config::DbReachFacts::FILE);
    std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Read the host-written `_l4.json` L4 (UDP) reach facts from the metadata image. Absent/malformed
/// ⇒ default (no ports, empty transit secret), so the agent starts no land-forward — fail-closed,
/// never a silent unauthenticated UDP surface on the hostile L2 segment (P0-L4-8/-9). Sibling of
/// [`load_db_reach_facts`]; the same host-authored `_`-channel family.
pub(crate) fn load_l4_facts(serve_dir: &Path) -> jkbase_common::config::L4Facts {
    let path = serve_dir.join(jkbase_common::config::L4Facts::FILE);
    std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
