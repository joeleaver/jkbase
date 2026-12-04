//! Whether `/cache` really is the persistent cache drive (`vde`).
//!
//! The lifecycle mounts `/dev/vde` at `/cache` and falls back to a tmpfs when that fails (no
//! drive attached, or a corrupt image). Two things must tell the cases apart: the seal-time
//! flush (a tmpfs "syncs" fine, and the host would then re-capture a broken image on every
//! build instead of dropping it) and the Dockerfile buildpack's choice of container storage (the
//! tmpfs would put multi-GiB storage in guest RAM).

/// Where the lifecycle mounts the cache drive.
pub const CACHE_MOUNTPOINT: &str = "/cache";
/// The cache drive's device node.
pub const CACHE_DEVICE: &str = "/dev/vde";

/// `true` iff, in a `/proc/self/mounts` listing, the mount visible at [`CACHE_MOUNTPOINT`] is
/// [`CACHE_DEVICE`] as a read-write ext4. The visible mount is the LAST entry for the
/// mountpoint (a later mount stacks on top), so a tmpfs over the drive reads as not mounted, and
/// so does a drive ext4 remounted read-only after an error. Pure, for tests.
pub fn is_cache_drive_mounted(mounts: &str) -> bool {
    let mut visible = mounts.lines().filter_map(|l| {
        let mut f = l.split_whitespace();
        let (dev, at, fstype, opts) = (f.next()?, f.next()?, f.next()?, f.next()?);
        (at == CACHE_MOUNTPOINT).then_some((dev, fstype, opts))
    });
    visible.next_back().is_some_and(|(dev, fstype, opts)| {
        dev == CACHE_DEVICE && fstype == "ext4" && opts.split(',').any(|o| o == "rw")
    })
}

/// [`is_cache_drive_mounted`] for this process's mount table. An unreadable table reads as
/// not mounted (fails toward "nothing persists").
pub fn cache_drive_mounted() -> bool {
    std::fs::read_to_string("/proc/self/mounts").is_ok_and(|m| is_cache_drive_mounted(&m))
}

#[cfg(test)]
mod tests {
    use super::is_cache_drive_mounted;

    const ROOT: &str = "/dev/vda / ext4 ro,relatime 0 0\n/dev/vdb /scratch ext4 rw,relatime 0 0\n";

    #[test]
    fn the_drive_mounted_read_write_counts() {
        let m = format!("{ROOT}/dev/vde /cache ext4 rw,relatime 0 0\n");
        assert!(is_cache_drive_mounted(&m));
    }

    #[test]
    fn the_tmpfs_fallback_does_not() {
        let m = format!("{ROOT}tmpfs /cache tmpfs rw,relatime 0 0\n");
        assert!(!is_cache_drive_mounted(&m));
        assert!(!is_cache_drive_mounted(ROOT), "nothing at /cache");
        assert!(!is_cache_drive_mounted(""));
    }

    #[test]
    fn only_the_mount_on_top_counts() {
        let over = format!("{ROOT}/dev/vde /cache ext4 rw 0 0\ntmpfs /cache tmpfs rw 0 0\n");
        assert!(
            !is_cache_drive_mounted(&over),
            "a tmpfs stacked over the drive hides it"
        );
        let under = format!("{ROOT}tmpfs /cache tmpfs rw 0 0\n/dev/vde /cache ext4 rw 0 0\n");
        assert!(is_cache_drive_mounted(&under));
    }

    #[test]
    fn a_read_only_or_foreign_mount_does_not() {
        assert!(
            !is_cache_drive_mounted("/dev/vde /cache ext4 ro,relatime 0 0\n"),
            "remounted ro after an error"
        );
        assert!(
            !is_cache_drive_mounted("/dev/vdb /cache ext4 rw 0 0\n"),
            "another device"
        );
        assert!(
            !is_cache_drive_mounted("/dev/vde /cache xfs rw 0 0\n"),
            "another fs type"
        );
        assert!(
            !is_cache_drive_mounted("/dev/vde /cache/x ext4 rw 0 0\n"),
            "a path under it"
        );
        assert!(
            !is_cache_drive_mounted("/dev/vde /cache ext4 rwx,errors=rw 0 0\n"),
            "no `rw` option itself"
        );
        assert!(
            !is_cache_drive_mounted("/dev/vde /cache ext4\n"),
            "a truncated line"
        );
    }
}
