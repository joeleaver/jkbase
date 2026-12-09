//! VM bring-up the agent does as PID 1 before it serves: kernel filesystems, entropy, the
//! content/data drives, the host-authored facts files, guest loopback setup and the layered
//! (optionally dm-verity-checked) erofs runtime mounts.

use crate::dmverity;
use jkbase_common::layers::RuntimeLayers;
use std::collections::HashMap;
use std::net::Ipv4Addr;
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

/// Guest loopback MTU (bytes) the agent sets when a project serves L4 UDP ports. The default `lo`
/// MTU is 65536, which LIES to a loopback-bound server about the real path: it then emits UDP
/// datagrams far larger than the ~1500-MTU host↔guest transit leg (and the ~1500 client path) can
/// carry, so an oversized reply — e.g. a TS3 channel-list sync for a POPULATED server — EMSGSIZE-
/// drops on the agent's transit send and never reaches the client (a deterministic large-datagram
/// failure; small syncs fit and work). Lowering `lo` to ~1400 makes the app size its datagrams to
/// fit BOTH the 32-byte transit header AND the 1500 client leg — exactly as it would on a normal
/// 1500-MTU public interface (which is why TS3 works on dedicated hosting). Value leaves margin:
/// a ≤1372-byte UDP payload + 32 transit + 28 IP/UDP = ≤1432 < 1500 on the transit leg, and
/// ≤1400 < 1500 on the client leg. Scoped to L4 projects so DB/function-only loopback throughput
/// is untouched. (A companion transit-MTU bump to also carry a FULL-1500 client→guest datagram in
/// the FORWARD direction is a follow-up — TS3 clients send small datagrams, so it isn't blocking.)
pub(crate) const L4_GUEST_LOOPBACK_MTU: i32 = 1400;

/// Set the guest loopback interface MTU via `SIOCSIFMTU` (no iproute2 dependency — the runtime
/// rootfs is a minimal apko userland; the agent already drives raw `ioctl`s). Best-effort: on any
/// failure the app still runs (only large loopback datagrams would be affected), so we log, not
/// bail.
pub(crate) fn set_loopback_mtu(mtu: i32) -> std::io::Result<()> {
    // `libc::ioctl`'s request arg is `c_int` on musl (the shipped target) and `c_ulong` on glibc
    // (the dev-host debug build); match each so both compile.
    #[cfg(target_env = "musl")]
    const SIOCSIFMTU: libc::c_int = 0x8922;
    #[cfg(not(target_env = "musl"))]
    const SIOCSIFMTU: libc::c_ulong = 0x8922;
    // struct ifreq: `char ifr_name[16]` then a union whose first member is `int ifr_mtu`
    // (40 bytes total on x86_64). Set name = "lo", mtu at offset 16.
    let mut req = [0u8; 40];
    req[..2].copy_from_slice(b"lo");
    req[16..20].copy_from_slice(&mtu.to_ne_bytes());
    // SAFETY: AF_INET dgram socket + a correctly-sized, correctly-laid-out ifreq; fd is closed
    // before returning on every path.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let rc = libc::ioctl(fd, SIOCSIFMTU, req.as_mut_ptr());
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if rc < 0 {
            return Err(err);
        }
    }
    Ok(())
}

/// Add `addr/32` to `lo`, host scope, via one rtnetlink `RTM_NEWADDR` — the L4 flow source
/// (`l4_forward::L4_FLOW_SOURCE_ADDR`). Netlink, not `SIOCSIFADDR` on a `lo:` alias: the ioctl
/// creates the address with its CLASSFUL mask (a /8 for `10.x`) and needs a second
/// `SIOCSIFNETMASK` to narrow it, so for a moment — or for good, if the second call fails — all of
/// `10.0.0.0/8` would route into `lo`. `RTM_NEWADDR` installs the /32 atomically. `NLM_F_REPLACE`
/// makes it idempotent across an agent restart. Same no-iproute2 constraint as
/// [`set_loopback_mtu`]. Best-effort: the caller falls back to a `127.0.0.1` flow source.
pub(crate) fn add_loopback_flow_source(addr: Ipv4Addr) -> std::io::Result<()> {
    // SAFETY: `if_nametoindex` reads a NUL-terminated name; the netlink socket is closed on every
    // path; every buffer handed to the kernel is a correctly-sized local array.
    unsafe {
        let ifindex = libc::if_nametoindex(c"lo".as_ptr());
        if ifindex == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let result = (|| {
            let req = rtm_newaddr_request(ifindex, addr, 1);
            let mut kernel: libc::sockaddr_nl = std::mem::zeroed();
            kernel.nl_family = libc::AF_NETLINK as libc::sa_family_t;
            let sent = libc::sendto(
                fd,
                req.as_ptr().cast(),
                req.len(),
                0,
                (&kernel as *const libc::sockaddr_nl).cast(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            );
            if sent < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // NLM_F_ACK ⇒ the kernel answers with NLMSG_ERROR carrying 0 (ok) or -errno.
            let mut ack = [0u8; 256];
            let n = libc::recv(fd, ack.as_mut_ptr().cast(), ack.len(), 0);
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            parse_netlink_ack(&ack[..n as usize])
        })();
        libc::close(fd);
        result
    }
}

/// The 40-byte `RTM_NEWADDR` request for [`add_loopback_flow_source`]: `nlmsghdr` (16) +
/// `ifaddrmsg` (8) + `IFA_LOCAL` and `IFA_ADDRESS` rtattrs (8 each). Header fields are host byte
/// order; the address is network order. Pure, so the layout is unit-tested without privileges.
pub(crate) fn rtm_newaddr_request(ifindex: u32, addr: Ipv4Addr, seq: u32) -> [u8; 40] {
    const RTM_NEWADDR: u16 = 20;
    const NLM_F_REQUEST: u16 = 0x001;
    const NLM_F_ACK: u16 = 0x004;
    const NLM_F_REPLACE: u16 = 0x100;
    const NLM_F_CREATE: u16 = 0x400;
    const IFA_ADDRESS: u16 = 1;
    const IFA_LOCAL: u16 = 2;
    const IFA_F_PERMANENT: u8 = 0x80;
    const RT_SCOPE_HOST: u8 = 254;
    let mut m = [0u8; 40];
    // nlmsghdr { len, type, flags, seq, pid = 0 (the kernel) }
    m[0..4].copy_from_slice(&40u32.to_ne_bytes());
    m[4..6].copy_from_slice(&RTM_NEWADDR.to_ne_bytes());
    let flags = NLM_F_REQUEST | NLM_F_ACK | NLM_F_REPLACE | NLM_F_CREATE;
    m[6..8].copy_from_slice(&flags.to_ne_bytes());
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    // ifaddrmsg { family, prefixlen, flags, scope, index }
    m[16] = libc::AF_INET as u8;
    m[17] = 32;
    m[18] = IFA_F_PERMANENT;
    m[19] = RT_SCOPE_HOST;
    m[20..24].copy_from_slice(&ifindex.to_ne_bytes());
    // rtattr { len = 8, type } + the 4-byte address, twice.
    for (off, ty) in [(24, IFA_LOCAL), (32, IFA_ADDRESS)] {
        m[off..off + 2].copy_from_slice(&8u16.to_ne_bytes());
        m[off + 2..off + 4].copy_from_slice(&ty.to_ne_bytes());
        m[off + 4..off + 8].copy_from_slice(&addr.octets());
    }
    m
}

/// Read the kernel's `NLMSG_ERROR` ack: `nlmsghdr` (16) then an `i32` that is 0 on success or a
/// negative errno. Anything else (short read, unexpected type) is an error — fail toward the
/// `127.0.0.1` fallback, never toward assuming the alias exists.
pub(crate) fn parse_netlink_ack(buf: &[u8]) -> std::io::Result<()> {
    const NLMSG_ERROR: u16 = 2;
    if buf.len() < 20 || u16::from_ne_bytes([buf[4], buf[5]]) != NLMSG_ERROR {
        return Err(std::io::Error::other("unexpected rtnetlink reply"));
    }
    match i32::from_ne_bytes([buf[16], buf[17], buf[18], buf[19]]) {
        0 => Ok(()),
        e => Err(std::io::Error::from_raw_os_error(-e)),
    }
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

pub(crate) fn is_pid1() -> bool {
    std::process::id() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Byte layout of the `RTM_NEWADDR` request — the part a typo would silently break (the kernel
    /// would EINVAL and the agent would fall back to a `127.0.0.1` flow source).
    #[test]
    fn rtm_newaddr_request_layout() {
        let addr = std::net::Ipv4Addr::new(10, 254, 254, 1);
        let m = super::rtm_newaddr_request(1, addr, 7);
        let u16_at = |o: usize| u16::from_ne_bytes([m[o], m[o + 1]]);
        let u32_at = |o: usize| u32::from_ne_bytes([m[o], m[o + 1], m[o + 2], m[o + 3]]);
        assert_eq!(u32_at(0), 40, "nlmsg_len covers the whole message");
        assert_eq!(u16_at(4), 20, "RTM_NEWADDR");
        assert_eq!(
            u16_at(6),
            0x001 | 0x004 | 0x100 | 0x400,
            "REQUEST|ACK|REPLACE|CREATE"
        );
        assert_eq!(u32_at(8), 7, "seq");
        assert_eq!(u32_at(12), 0, "pid 0 = addressed to the kernel");
        assert_eq!(m[16], libc::AF_INET as u8);
        assert_eq!(
            m[17], 32,
            "a /32 — never a prefix that would route a range into lo"
        );
        assert_eq!(
            m[19], 254,
            "host scope: never auto-picked as a source for eth0 traffic"
        );
        assert_eq!(u32_at(20), 1, "ifindex");
        for (off, ty) in [(24, 2u16), (32, 1u16)] {
            assert_eq!(u16_at(off), 8, "rtattr len");
            assert_eq!(u16_at(off + 2), ty, "IFA_LOCAL then IFA_ADDRESS");
            assert_eq!(
                &m[off + 4..off + 8],
                &addr.octets(),
                "address in network order"
            );
        }
    }

    #[test]
    fn netlink_ack_parsing_fails_toward_the_fallback() {
        let ack = |ty: u16, err: i32| {
            let mut b = vec![0u8; 36];
            b[4..6].copy_from_slice(&ty.to_ne_bytes());
            b[16..20].copy_from_slice(&err.to_ne_bytes());
            b
        };
        assert!(super::parse_netlink_ack(&ack(2, 0)).is_ok());
        let eperm = super::parse_netlink_ack(&ack(2, -libc::EPERM)).unwrap_err();
        assert_eq!(eperm.raw_os_error(), Some(libc::EPERM));
        assert!(
            super::parse_netlink_ack(&ack(3, 0)).is_err(),
            "not NLMSG_ERROR"
        );
        assert!(super::parse_netlink_ack(&[0u8; 8]).is_err(), "short read");
    }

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
