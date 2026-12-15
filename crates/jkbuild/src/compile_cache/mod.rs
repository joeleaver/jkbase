//! The compile cache (design `docs/rust-compile-cache-design.md`): the per-(project, target)
//! drive holding cargo's `target/` between builds.
//!
//! The host attaches it only AFTER the seal. Until then `vdf` is an all-zero 8-sector placeholder,
//! so nothing that runs while the network is up — this binary's FETCH, the kernel's probe of the
//! device — ever reads what an earlier COMPILE wrote (§2.1). After the seal the guest waits for the
//! drive to grow, mounts it, makes room, assigns content-derived source mtimes ([`mtimes`]) and
//! records them before anything compiles. The buildpack then binds the cached `target/` over the
//! target directory cargo would use anyway ([`CompileCache::bind`], keyed on a [`stamp`]). After
//! COMPILE it raises the manifest's high-water mark, flushes, unmounts and prints
//! [`COMPILE_CACHE_SYNCED_MARKER`]; without that marker the host deletes the image. Every failure
//! here means building as before, with `target/` on scratch.

pub mod mtimes;
pub mod report;
pub mod retry;
pub mod stamp;

use jkbuild_types::{COMPILE_CACHE_CMDLINE_KEY, COMPILE_CACHE_SYNCED_MARKER};
use report::Cold;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where the guest mounts the compile cache: under the init's own `/run` tmpfs, since the
/// toolchain root is read-only (a mountpoint can't be made there) and anywhere under
/// `/scratch` would overlap the workspace it is bound into.
pub const MOUNTPOINT: &str = "/run/ccache";
/// Its device node: always the drive after the warm cache (`vde`), which the host requires.
pub const DEVICE: &str = "/dev/vdf";
/// The sysfs size (512-byte sectors) of [`DEVICE`].
const SYSFS_SIZE: &str = "/sys/block/vdf/size";
/// The scratch drive's mount: what a cold build has for `target/` today.
const SCRATCH: &str = "/scratch";
/// Size of the host's placeholder (4 KiB).
pub const PLACEHOLDER_SECTORS: u64 = 8;
/// How long the guest waits after the seal for the attach to show (it lands ~0.2 s after the
/// host resumes the VM; a host that failed the attach just costs this once).
const ATTACH_WAIT: Duration = Duration::from_secs(10);

/// Whether this build should expect a compile cache after the seal: the host said so on the
/// cmdline AND `vdf` is, right now (before the seal), exactly the placeholder. Read BEFORE the
/// seal: a `vdf` that is anything else at boot is not the drive the host promised.
pub fn expected_at_boot(cmdline: &str) -> bool {
    expected(cmdline, read_sectors(SYSFS_SIZE))
}

fn expected(cmdline: &str, vdf_sectors: Option<u64>) -> bool {
    crate::lifecycle::parse_cmdline_value(cmdline, COMPILE_CACHE_CMDLINE_KEY).as_deref()
        == Some("1")
        && vdf_sectors == Some(PLACEHOLDER_SECTORS)
}

/// Bytes and inodes: a filesystem's free room, or what a cold build needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    pub bytes: u64,
    pub inodes: u64,
}

impl Room {
    fn covers(&self, need: &Room) -> bool {
        self.bytes >= need.bytes && self.inodes >= need.inodes
    }
}

/// A mounted compile cache, between the seal and the end of COMPILE. Dropping it without
/// [`CompileCache::finish`] prints no marker, so the host deletes the image.
#[derive(Debug)]
pub struct CompileCache {
    root: PathBuf,
    manifest: mtimes::Manifest,
    /// Where [`Self::bind`] mounted the cached `target/`, to unmount first at the end.
    bound: Option<PathBuf>,
    /// [`Self::bind`] found the cached `target/` non-empty: this compile ran warm, so a failure
    /// may be the cache's doing ([`retry`]).
    warm: bool,
    /// Why this build's `target/` was emptied, if it was (the first reason; [`report`]).
    cold: Option<Cold>,
}

/// Recorded on the cache when a warm compile failed and the cold retry built: this app's
/// workspace doesn't survive a warm build (e.g. a build script that writes generated sources
/// into the tree, which a fresh workspace lacks while its run is still fresh). Later builds then
/// start cold at once rather than paying a doomed warm attempt first. Cleared with a toolchain
/// change (the stamp); the host's lineage rotation (7 days) also starts a fresh image.
const COLD_ONLY: &str = "cold-only";

impl CompileCache {
    /// Attach after the seal (module docs). `None` — build as before — when not expected, the
    /// drive never grows, the mount fails, or the workspace's mtimes can't be assigned/recorded.
    pub fn attach_after_seal(expected: bool, workspace: &Path) -> Option<Self> {
        if !expected {
            return None;
        }
        if !wait_for_attach() {
            report::log("jkbuild: compile cache: not attached after the seal; building cold\n");
            return None;
        }
        let root = PathBuf::from(MOUNTPOINT);
        if let Err(e) = std::fs::create_dir_all(&root).and_then(|()| mount_cache(&root)) {
            report::log(&format!("jkbuild: compile cache: could not be mounted ({e}); building cold\n"));
            return None;
        }
        let prepared = statvfs(Path::new(SCRATCH)).and_then(|scratch| {
            Self::prepare(root.clone(), workspace, scratch.total, |p| statvfs(p).map(|s| s.free), mtimes::now())
        });
        match prepared {
            Ok(cc) => Some(cc),
            Err(e) => {
                report::log(&format!("jkbuild: compile cache: could not be prepared ({e}); building cold\n"));
                unmount(&root);
                None
            }
        }
    }

    /// The mounted-cache half of [`Self::attach_after_seal`], testable on a plain directory: the
    /// room guarantee, then source mtimes for `workspace` from the manifest, recorded (durably)
    /// before anything compiles against them.
    pub(crate) fn prepare(
        root: PathBuf,
        workspace: &Path,
        cold_need: Room,
        free: impl Fn(&Path) -> std::io::Result<Room>,
        now: mtimes::Nanos,
    ) -> std::io::Result<Self> {
        let target = root.join("target");
        let mut cold = None;
        // §2.2 room guarantee: a cold build never has less room for `target/` than today.
        if !free(&root)?.covers(&cold_need) {
            remove_dir_if_present(&target)?;
            cold = Some(Cold::ShortOfRoom);
            if !free(&root)?.covers(&cold_need) {
                return Err(std::io::Error::other(
                    "the compile cache is smaller than the scratch drive",
                ));
            }
        }
        if root.join(COLD_ONLY).exists() {
            remove_dir_if_present(&target)?;
            cold = cold.or(Some(Cold::ColdOnly));
        }
        let manifest_path = root.join("mtimes");
        let previous = match mtimes::load(&manifest_path) {
            Some(m) => m,
            None => {
                // A `target/` built against unknown source mtimes can't be trusted fresh.
                remove_dir_if_present(&target)?;
                cold = cold.or(Some(Cold::NoEarlierBuild));
                mtimes::Manifest::default()
            }
        };
        let t = mtimes::build_time(now, previous.high_water);
        let manifest = mtimes::normalize(workspace, &previous, t)?;
        mtimes::store(&manifest_path, &manifest)?;
        Ok(Self {
            root,
            manifest,
            bound: None,
            warm: false,
            cold,
        })
    }

    /// The cached `target/` (on the cache drive).
    pub fn target_dir(&self) -> PathBuf {
        self.root.join("target")
    }

    /// Put the cached `target/` where cargo will look, `target_dir` (what `cargo metadata`
    /// reports, so every path the build sees is the one it would see without a cache), after
    /// keying it on `stamp` ([`stamp::compose`]): a different stamp clears it first. Space, not
    /// safety, except for vendored sources (design §4.1). On an error the build runs with
    /// `target/` where it would be anyway; the cache is still flushed and kept unchanged.
    pub fn bind(&mut self, stamp: &str, target_dir: &Path) -> std::io::Result<()> {
        if self.bound.is_some() {
            return Err(std::io::Error::other("the compile cache is already bound"));
        }
        if !target_dir.is_absolute() || target_dir.starts_with(&self.root) || self.root.starts_with(target_dir) {
            return Err(std::io::Error::other(format!(
                "target directory {} can't hold the compile cache",
                target_dir.display()
            )));
        }
        self.key(stamp)?;
        let warm = std::fs::read_dir(self.target_dir())?.next().is_some();
        std::fs::create_dir_all(target_dir)?;
        bind_mount(&self.target_dir(), target_dir)?;
        self.bound = Some(target_dir.to_path_buf());
        self.warm = warm;
        Ok(())
    }

    /// This compile ran against a non-empty cached `target/`.
    pub fn bound_warm(&self) -> bool {
        self.warm
    }

    /// The build-log line for the bound cache: warm, or cold and why ([`report`]).
    pub fn describe(&self) -> String {
        report::bound(self.warm, self.cold)
    }

    /// Empty the cached `target/` for a cold retry in the same build: unbind it and clear it, so
    /// the retry's own [`Self::bind`] binds an empty one (same stamp, so kept).
    pub fn clear_for_cold_retry(&mut self) -> std::io::Result<()> {
        if let Some(at) = self.bound.take()
            && !unmount(&at)
        {
            return Err(std::io::Error::other("could not unbind the compile cache"));
        }
        self.warm = false;
        self.cold = Some(Cold::Retry);
        remove_dir_if_present(&self.target_dir())
    }

    /// Record that this app builds only cold ([`COLD_ONLY`]).
    pub fn mark_cold_only(&self) -> std::io::Result<()> {
        std::fs::write(self.root.join(COLD_ONLY), b"")
    }

    /// Key the cached `target/` on `stamp`: clear it when the recorded stamp differs (or is
    /// missing), then record `stamp`. Leaves `target/` existing.
    fn key(&mut self, stamp: &str) -> std::io::Result<()> {
        let path = self.root.join("stamp");
        let recorded = std::fs::read(&path).ok();
        if recorded.as_deref() != Some(stamp.as_bytes()) {
            // A toolchain change outranks cold-only: it clears the mark below, so the next
            // build gets a warm chance again.
            self.cold = match (recorded.is_some(), self.cold) {
                (true, None | Some(Cold::ColdOnly)) => Some(Cold::ToolchainChanged),
                (false, None) => Some(Cold::NoEarlierBuild),
                (_, kept) => kept,
            };
            remove_dir_if_present(&self.target_dir())?;
            remove_file_if_present(&self.root.join(COLD_ONLY))?;
            std::fs::write(&path, stamp)?;
        }
        std::fs::create_dir_all(self.target_dir())
    }

    /// After COMPILE, whatever its result: unbind, raise the manifest's high-water mark to now,
    /// flush, unmount, and print the marker the host keeps the image on. Any failure prints
    /// nothing (the host then deletes the image).
    pub fn finish(mut self) {
        self.manifest.high_water = self.manifest.high_water.max(mtimes::now());
        let ok = self.bound.as_deref().is_none_or(unmount)
            && mtimes::store(&self.root.join("mtimes"), &self.manifest).is_ok()
            && syncfs(&self.root)
            && unmount(&self.root);
        if ok {
            report::log("jkbuild: compile cache: flushed for the next build\n");
            println!("{COMPILE_CACHE_SYNCED_MARKER}");
            let _ = std::io::stdout().flush();
        } else {
            report::log("jkbuild: compile cache: could not be saved; the next build starts cold\n");
        }
    }

    #[cfg(test)]
    pub(crate) fn manifest(&self) -> &mtimes::Manifest {
        &self.manifest
    }
}

/// Wait up to [`ATTACH_WAIT`] for `vdf` to grow past the placeholder.
fn wait_for_attach() -> bool {
    let started = Instant::now();
    loop {
        if read_sectors(SYSFS_SIZE).is_some_and(|s| s > PLACEHOLDER_SECTORS) {
            return true;
        }
        if started.elapsed() > ATTACH_WAIT {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn read_sectors(path: &str) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn remove_file_if_present(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn remove_dir_if_present(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn cstr(p: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other)
}

fn mount_cache(at: &Path) -> std::io::Result<()> {
    let (src, dst, fs) = (cstr(Path::new(DEVICE))?, cstr(at)?, cstr(Path::new("ext4"))?);
    // SAFETY: valid NUL-terminated strings; no mount data.
    let r = unsafe {
        libc::mount(
            src.as_ptr(),
            dst.as_ptr(),
            fs.as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV,
            std::ptr::null(),
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn bind_mount(from: &Path, onto: &Path) -> std::io::Result<()> {
    let (src, dst) = (cstr(from)?, cstr(onto)?);
    // SAFETY: valid NUL-terminated strings; a bind mount takes no fstype or data.
    let r = unsafe {
        libc::mount(
            src.as_ptr(),
            dst.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn unmount(at: &Path) -> bool {
    // SAFETY: valid NUL-terminated path.
    cstr(at).is_ok_and(|c| unsafe { libc::umount2(c.as_ptr(), 0) } == 0)
}

fn syncfs(at: &Path) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: syncfs on an fd this function owns.
    std::fs::File::open(at).is_ok_and(|d| unsafe { libc::syncfs(d.as_raw_fd()) } == 0)
}

/// A filesystem's size and free room.
struct FsRoom {
    total: Room,
    free: Room,
}

/// [`FsRoom`] of the filesystem holding `p` (free = what an unprivileged writer may use).
fn statvfs(p: &Path) -> std::io::Result<FsRoom> {
    let c = cstr(p)?;
    // SAFETY: valid path and a properly sized out-param.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let frsize = st.f_frsize as u64;
    Ok(FsRoom {
        total: Room {
            bytes: (st.f_blocks as u64).saturating_mul(frsize),
            inodes: st.f_files as u64,
        },
        free: Room {
            bytes: (st.f_bavail as u64).saturating_mul(frsize),
            inodes: st.f_favail as u64,
        },
    })
}

#[cfg(test)]
mod tests;
