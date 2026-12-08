//! Guest filesystem bring-up for the agent as PID 1: the pseudo-filesystems, entropy, the
//! metadata/content drive, the persistent data disk (and its online grow), and the dm-verity-checked
//! erofs layer stack the layered servers + managed DB overlay onto.

use crate::dmverity;
use jkbase_common::layers::RuntimeLayers;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(crate) fn mount_filesystems() {
    use std::ffi::CString;
    use std::ptr;

    let mounts = [
        ("/proc", "proc", "proc"),
        ("/sys", "sysfs", "sysfs"),
        ("/dev", "devtmpfs", "devtmpfs"),
        ("/tmp", "tmpfs", "tmpfs"),
        // chrony's writable runtime dir (driftfile + command socket) lives here.
        ("/run", "tmpfs", "tmpfs"),
    ];

    for (target, fstype, source) in &mounts {
        let _ = std::fs::create_dir_all(target);
        let src = CString::new(*source).unwrap();
        let tgt = CString::new(*target).unwrap();
        let fst = CString::new(*fstype).unwrap();
        unsafe {
            libc::mount(src.as_ptr(), tgt.as_ptr(), fst.as_ptr(), 0, ptr::null());
        }
    }
}

pub(crate) fn seed_entropy() {
    use std::io::Write;
    let mut seed = [0u8; 512];
    for chunk in seed.chunks_mut(8) {
        let tsc: u64;
        unsafe {
            std::arch::x86_64::_mm_lfence();
            tsc = std::arch::x86_64::_rdtsc();
        }
        let bytes = tsc.to_ne_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }

    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/urandom") {
        let _ = f.write_all(&seed);
    }

    if let Ok(f) = std::fs::OpenOptions::new().write(true).open("/dev/random") {
        use std::os::unix::io::AsRawFd;
        #[repr(C)]
        struct RandPoolInfo {
            entropy_count: i32,
            buf_size: i32,
            buf: [u8; 512],
        }
        let mut info = RandPoolInfo {
            entropy_count: 512 * 8,
            buf_size: 512,
            buf: seed,
        };
        unsafe {
            libc::ioctl(f.as_raw_fd(), 0x40085203, &mut info as *mut _);
        }
    }
}

pub(crate) fn mount_content_drive(target: &str) {
    use std::ffi::CString;
    use std::ptr;

    let device = "/dev/vdb";
    if !std::path::Path::new(device).exists() {
        return;
    }

    let _ = std::fs::create_dir_all(target);
    let src = CString::new(device).unwrap();
    let tgt = CString::new(target).unwrap();
    let fst = CString::new("ext4").unwrap();

    let flags = libc::MS_RDONLY;
    let ret = unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), fst.as_ptr(), flags, ptr::null()) };
    if ret != 0 {
        eprintln!(
            "failed to mount {device} at {target}: {}",
            std::io::Error::last_os_error()
        );
    }
}

pub(crate) fn mount_data_disk(device: Option<&str>) {
    use std::ffi::CString;
    use std::ptr;

    // The host writes the data-disk device into _layers.json. Fall back to the
    // legacy fixed slot for pre-layered content images, where the data disk was
    // attached right after the content drive (/dev/vdc). With no layers attached,
    // the layered layout also lands the data disk at /dev/vdc, so this is safe.
    let device = device.unwrap_or("/dev/vdc");
    let target = "/mnt/data";

    if !std::path::Path::new(device).exists() {
        return;
    }

    let _ = std::fs::create_dir_all(target);
    let src = CString::new(device).unwrap();
    let tgt = CString::new(target).unwrap();
    let fst = CString::new("ext4").unwrap();

    let ret = unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), fst.as_ptr(), 0, ptr::null()) };
    if ret == 0 {
        // Off the boot path: a big grow zeroes new inode tables (~1.5% of the added size) and
        // must not stall agent readiness. ext4 online resize is safe under concurrent writers.
        let dev = device.to_string();
        std::thread::spawn(move || {
            if let Err(e) = grow_data_fs(&dev, target) {
                eprintln!("data disk: online grow failed (keeping the current size): {e}");
            }
        });
        let _ = std::fs::create_dir_all("/mnt/data/volumes");
    } else {
        eprintln!(
            "failed to mount {device} at {target}: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Grow the mounted data-disk ext4 online to fill its device. The host only ever extends the
/// backing device when `[database].size` is raised — growing the filesystem is the guest's job,
/// because the host must never parse a guest filesystem. A no-op when the fs already fills the
/// device (the kernel returns early).
pub(crate) fn grow_data_fs(device: &str, mountpoint: &str) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    const BLKGETSIZE64: u32 = 0x8008_1272; // _IOR(0x12, 114, u64)
    const EXT4_IOC_RESIZE_FS: u32 = 0x4008_6610; // _IOW('f', 16, u64)

    let dev = std::fs::File::open(device)?;
    let mut dev_bytes: u64 = 0;
    if unsafe { libc::ioctl(dev.as_raw_fd(), BLKGETSIZE64 as _, &mut dev_bytes) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fs = std::fs::File::open(mountpoint)?;
    let statfs = |f: &std::fs::File| -> std::io::Result<libc::statvfs> {
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatvfs(f.as_raw_fd(), &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(st)
    };
    let before = statfs(&fs)?;
    let block = before.f_frsize;
    if block == 0 {
        return Ok(());
    }
    let mut new_blocks: u64 = dev_bytes / block;
    if unsafe { libc::ioctl(fs.as_raw_fd(), EXT4_IOC_RESIZE_FS as _, &mut new_blocks) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let after = statfs(&fs)?;
    if after.f_blocks > before.f_blocks {
        eprintln!(
            "data disk: grew fs from {} to {} MiB",
            (before.f_blocks * block) >> 20,
            (after.f_blocks * block) >> 20
        );
    }
    Ok(())
}

/// dm-verity mapper name for a layer block device (e.g. `/dev/vdc` → `jkverity-vdc`):
/// stable, unique per device, and within `dmverity::activate`'s accepted name charset.
pub(crate) fn verity_name(device: &str) -> String {
    let base = Path::new(device)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dev");
    format!("jkverity-{base}")
}

/// Mount an erofs filesystem read-only from `source` (a raw block device or an
/// activated `/dev/mapper` verity node) at `target`.
pub(crate) fn mount_erofs_ro(source: &Path, target: &Path) -> std::io::Result<()> {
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

/// Mount each distinct erofs layer block device read-only under /tmp/layers, and
/// return (`server name` → its ordered lowerdir mountpoints, the managed DB's ordered
/// lowerdir mountpoints if declared). App first, base last. A server (or the DB) whose
/// layers don't all mount is omitted (it won't be started layered).
pub(crate) fn mount_layers(
    rl: &RuntimeLayers,
) -> (HashMap<String, Vec<PathBuf>>, Option<Vec<PathBuf>>) {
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
    // Every distinct device referenced by any tenant server OR the managed DB overlay.
    let mut layer_lists: Vec<&Vec<String>> = rl.servers.values().map(|s| &s.layers).collect();
    if let Some(db) = &rl.database {
        layer_lists.push(&db.layers);
    }
    for layers in layer_lists {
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

    // Resolve each server's ordered devices to mountpoints.
    let mut map: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for (name, server) in &rl.servers {
        let mut dirs = Vec::with_capacity(server.layers.len());
        let mut ok = true;
        for device in &server.layers {
            match mounted.get(device) {
                Some(mp) => dirs.push(mp.clone()),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && !dirs.is_empty() {
            map.insert(name.clone(), dirs);
        } else {
            eprintln!("server '{name}' has unmounted layers; will not start layered");
        }
    }

    // Resolve the managed DB overlay (lowerdir=rhypedb:base) to mountpoints, if declared.
    let database = rl.database.as_ref().and_then(|db| {
        let mut dirs = Vec::with_capacity(db.layers.len());
        for device in &db.layers {
            match mounted.get(device) {
                Some(mp) => dirs.push(mp.clone()),
                None => {
                    eprintln!("managed DB has an unmounted layer ({device}); will not start");
                    return None;
                }
            }
        }
        (!dirs.is_empty()).then_some(dirs)
    });

    (map, database)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real online grow: a loop-mounted 32 MiB ext4 whose backing file is then extended
    /// to 64 MiB (what the host does) grows to fill it. Needs root + losetup + mkfs.ext4:
    ///   sudo -E cargo test -p jkbase-agent -- --ignored grow_data_fs_fills_a_grown_device
    #[test]
    #[ignore = "needs root + losetup + mkfs.ext4"]
    fn grow_data_fs_fills_a_grown_device() {
        use std::process::Command;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("jkb-grow-{nanos}"));
        let (img, mnt) = (base.join("d.img"), base.join("mnt"));
        std::fs::create_dir_all(&mnt).unwrap();
        let mib = 1024 * 1024u64;
        std::fs::File::create(&img)
            .unwrap()
            .set_len(32 * mib)
            .unwrap();
        assert!(
            Command::new("mkfs.ext4")
                .args(["-F", "-q"])
                .arg(&img)
                .status()
                .unwrap()
                .success()
        );
        let out = Command::new("losetup")
            .args(["--find", "--show"])
            .arg(&img)
            .output()
            .unwrap();
        let dev = String::from_utf8(out.stdout).unwrap().trim().to_string();
        assert!(
            Command::new("mount")
                .arg(&dev)
                .arg(&mnt)
                .status()
                .unwrap()
                .success()
        );
        let size = || {
            let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
            let c = std::ffi::CString::new(mnt.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::statvfs(c.as_ptr(), &mut st) }, 0);
            st.f_blocks * st.f_frsize
        };
        let before = size();
        // No-op when the fs already fills the device.
        grow_data_fs(&dev, mnt.to_str().unwrap()).unwrap();
        assert_eq!(size(), before);
        // Host side: extend the backing file + refresh the loop size.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&img)
            .unwrap()
            .set_len(64 * mib)
            .unwrap();
        assert!(
            Command::new("losetup")
                .args(["-c", &dev])
                .status()
                .unwrap()
                .success()
        );
        grow_data_fs(&dev, mnt.to_str().unwrap()).unwrap();
        let after = size();
        let _ = Command::new("umount").arg(&mnt).status();
        let _ = Command::new("losetup").args(["-d", &dev]).status();
        let _ = std::fs::remove_dir_all(&base);
        assert!(after > before + 28 * mib, "grew {before} -> {after}");
    }
}
