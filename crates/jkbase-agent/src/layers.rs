//! Mounts this boot's erofs layers (through dm-verity where the host gave a root hash) and turns
//! `_layers.json` into the overlay stacks the servers are composed from.

use crate::dmverity;
use jkbase_common::layers::{RuntimeLayers, ServerLayers};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// dm-verity mapper name for a layer block device (e.g. `/dev/vdc` → `jkverity-vdc`):
/// stable, unique per device, and within `dmverity::activate`'s accepted name charset.
fn verity_name(device: &str) -> String {
    let base = Path::new(device)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dev");
    format!("jkverity-{base}")
}

/// Mount an erofs filesystem read-only from `source` (a raw block device or an
/// activated `/dev/mapper` verity node) at `target`.
fn mount_erofs_ro(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::ptr;
    let src = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other("nul byte in source path"))?;
    let tgt = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other("nul byte in target path"))?;
    let fst = CString::new("erofs").unwrap();
    let ret = unsafe {
        libc::mount(
            src.as_ptr(),
            tgt.as_ptr(),
            fst.as_ptr(),
            libc::MS_RDONLY,
            ptr::null(),
        )
    };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The mounted layers of this boot, each as its overlay stack of mountpoints (app first, base
/// last). A stack with a layer that didn't mount isn't here, so what needs it isn't started.
#[derive(Default)]
pub(crate) struct MountedLayers {
    /// Tenant servers, by name.
    pub servers: HashMap<String, Vec<PathBuf>>,
    /// The managed database (`rhypedb:base`).
    pub database: Option<Vec<PathBuf>>,
    /// The mail server (`stalwart:base`).
    pub mail: Option<Vec<PathBuf>>,
}

/// Mount each distinct erofs layer block device read-only under /tmp/layers, and resolve the
/// overlay stacks that use them.
pub(crate) fn mount_layers(rl: &RuntimeLayers) -> MountedLayers {
    let base = Path::new("/tmp/layers");
    let _ = std::fs::create_dir_all(base);

    let mountpoint_for = |device: &str| -> PathBuf {
        let name = Path::new(device)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("dev");
        base.join(name)
    };

    // One clear diagnostic if integrity-enforced layers are declared but this guest
    // can't activate dm-verity (no device-mapper / no veritysetup) — those layers then
    // fail closed per-device below; this just names the root cause once up front.
    if !rl.verity.is_empty() && !dmverity::available() {
        eprintln!(
            "dm-verity required by {} shared layer(s) but device-mapper/veritysetup is \
             unavailable in this guest; verified layers will fail closed (their servers \
             will not start layered)",
            rl.verity.len()
        );
    }

    // Mount each distinct device exactly once. A device listed in `rl.verity` is an
    // integrity-enforced shared layer (the base / per-language runtime, whose poisoning
    // would hit every tenant): activate a dm-verity mapping pinned to its host-computed
    // root hash and mount erofs from the verified `/dev/mapper` node — a tampered block
    // then returns EIO. This is FAIL-CLOSED: if verity activation or the verified mount
    // fails we skip the layer (its server simply won't start layered), never falling
    // through to an unverified direct mount. A device ABSENT from `rl.verity` (the
    // per-tenant app layer — self-affecting + host-sha256-verified at attach — and any
    // pre-verity image) is mounted erofs directly.
    let mut mounted: HashMap<String, PathBuf> = HashMap::new();
    // Every distinct device referenced by a tenant server, the managed DB or the mail server.
    let stacks = rl.servers.values().chain(&rl.database).chain(&rl.mail);
    for ServerLayers { layers } in stacks {
        for device in layers {
            if mounted.contains_key(device) {
                continue;
            }
            if !Path::new(device).exists() {
                eprintln!("layer device {device} not present; skipping");
                continue;
            }
            let mp = mountpoint_for(device);
            let _ = std::fs::create_dir_all(&mp);

            if let Some(params) = rl.verity.get(device) {
                let name = verity_name(device);
                let dev = match dmverity::activate(&name, Path::new(device), params) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("dm-verity activation failed for {device}: {e}; layer skipped");
                        continue;
                    }
                };
                match mount_erofs_ro(dev.path(), &mp) {
                    Ok(()) => {
                        // The erofs mount now pins the mapping; disarm teardown-on-drop
                        // so dropping the handle here can't tear down the live mount.
                        dev.leak();
                        mounted.insert(device.clone(), mp);
                    }
                    Err(e) => {
                        // Mount failed: `dev` is still armed, so dropping it here tears
                        // the verity mapping down — no leaked dm device.
                        eprintln!(
                            "failed to mount verified erofs {device} at {}: {e}",
                            mp.display()
                        );
                    }
                }
            } else if let Err(e) = mount_erofs_ro(Path::new(device), &mp) {
                eprintln!("failed to mount erofs {device} at {}: {e}", mp.display());
            } else {
                mounted.insert(device.clone(), mp);
            }
        }
    }

    resolve(rl, &mounted)
}

/// Turn each stack's devices into mountpoints; a stack with a missing one is left out.
fn resolve(rl: &RuntimeLayers, mounted: &HashMap<String, PathBuf>) -> MountedLayers {
    let stack = |what: &str, stack: &ServerLayers| -> Option<Vec<PathBuf>> {
        let dirs: Option<Vec<PathBuf>> = stack
            .layers
            .iter()
            .map(|device| mounted.get(device).cloned())
            .collect();
        let dirs = dirs.filter(|dirs| !dirs.is_empty());
        if dirs.is_none() {
            eprintln!("{what} has unmounted layers; will not start");
        }
        dirs
    };
    MountedLayers {
        servers: rl
            .servers
            .iter()
            .filter_map(|(name, s)| Some((name.clone(), stack(&format!("server '{name}'"), s)?)))
            .collect(),
        database: rl.database.as_ref().and_then(|s| stack("managed DB", s)),
        mail: rl.mail.as_ref().and_then(|s| stack("mail server", s)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stack_with_a_missing_layer_is_left_out() {
        let stack = |devices: &[&str]| ServerLayers {
            layers: devices.iter().map(|d| d.to_string()).collect(),
        };
        let mut rl = RuntimeLayers::new();
        rl.servers.insert("api".into(), stack(&["app", "base"]));
        rl.servers.insert("bad".into(), stack(&["gone", "base"]));
        rl.database = Some(stack(&["gone", "base"]));
        rl.mail = Some(stack(&["stalwart", "base"]));
        let mounted = ["app", "base", "stalwart"]
            .map(|d| (d.to_string(), PathBuf::from(format!("/tmp/layers/{d}"))))
            .into();

        let m = resolve(&rl, &mounted);
        let dirs = |names: [&str; 2]| names.map(|n| PathBuf::from("/tmp/layers").join(n)).to_vec();
        assert_eq!(m.servers.len(), 1);
        assert_eq!(m.servers["api"], dirs(["app", "base"]), "top layer first");
        assert_eq!(m.database, None);
        assert_eq!(m.mail, Some(dirs(["stalwart", "base"])));

        rl.mail = Some(stack(&[]));
        assert_eq!(resolve(&rl, &mounted).mail, None, "no layers is no stack");
    }
}
