//! What a deployment tree says about the VMs and disks it needs, from the sidecars the host reads.
//!
//! The tree is tenant input: a raw `POST /deploy` tarball brings its own sidecars. So every reader
//! here is fail-safe: a missing, malformed or irregular file reads as the conservative default.

use std::path::Path;

/// The sidecar carrying `[volumes].size`.
pub const VOLUMES_SIDECAR: &str = "_volumes.json";
/// The sidecar carrying `[database]`.
pub const DATABASE_SIDECAR: &str = "_database.json";

/// A host-read sidecar of a deployment tree, only if it is a REGULAR file: a tenant-planted
/// symlink (a raw deploy tarball keeps them) must not let the tier/rules/size decisions read a file
/// outside the tree that the tenant can rewrite later. Activation refuses such trees; this
/// covers ones that predate that check.
pub fn read_tree_sidecar(deployment_dir: &Path, name: &str) -> Option<String> {
    let path = deployment_dir.join(name);
    let md = std::fs::symlink_metadata(&path).ok()?;
    if !md.file_type().is_file() {
        return None;
    }
    std::fs::read_to_string(&path).ok()
}

/// Whether any server of the deployment declares a volume.
pub fn deployment_has_volumes(deployment_dir: &Path) -> bool {
    let servers_dir = deployment_dir.join("_servers");
    if !servers_dir.exists() {
        return false;
    }
    for entry in std::fs::read_dir(&servers_dir).into_iter().flatten() {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json")
            && let Ok(content) = std::fs::read_to_string(&path)
            && content.contains("\"volumes\"")
            && content.contains("\"mount\"")
        {
            return true;
        }
    }
    false
}

/// True when the deployment declares a managed database (a host-baked `_database.json`).
pub fn deployment_has_database(deployment_dir: &Path) -> bool {
    read_tree_sidecar(deployment_dir, DATABASE_SIDECAR).is_some()
}

/// True when the deployment declares `[database] tier = "dedicated"`. A missing file or any other
/// tier is co-located (the default): only an explicit `"dedicated"` asks for the second VM.
pub fn deployment_is_dedicated(deployment_dir: &Path) -> bool {
    json_sidecar(deployment_dir, DATABASE_SIDECAR)
        .and_then(|v| {
            v.get("tier")
                .and_then(serde_json::Value::as_str)
                .map(|t| t.eq_ignore_ascii_case("dedicated"))
        })
        .unwrap_or(false)
}

/// The `size_mib` that sidecar `name` asks for. None in one far larger than any a build writes: that
/// is a tenant's own, and not worth the memory.
pub(crate) fn sidecar_size_mib(deployment_dir: &Path, name: &str) -> Option<u64> {
    const MAX_LEN: u64 = 1 << 20;
    let md = std::fs::symlink_metadata(deployment_dir.join(name)).ok()?;
    if md.len() > MAX_LEN {
        return None;
    }
    json_sidecar(deployment_dir, name)?
        .get("size_mib")?
        .as_u64()
}

fn json_sidecar(deployment_dir: &Path, name: &str) -> Option<serde_json::Value> {
    serde_json::from_str(&read_tree_sidecar(deployment_dir, name)?).ok()
}
