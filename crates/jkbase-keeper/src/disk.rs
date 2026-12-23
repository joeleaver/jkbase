//! The hard cap on what the keeper and its check VM ask of a spinning disk: a systemd drop-in, as
//! only the installer knows which disk that is (docs/keeper.md, "Install"). The numbers and the
//! device lookup are the builds'.

use anyhow::{Context, Result, bail};
use jkbase_common::disk_limits::{
    MAX_IOPS, MAX_MIBPS, backing_disks, is_rotational, throttle_device,
};
use std::collections::BTreeSet;
use std::fmt::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The drop-in that caps a unit on the disks under `dirs`, or `None` if none of them spins
/// (`always`: cap them all the same). A directory that isn't there is passed over; one whose
/// disk can't be told is an error, as a missing cap would show only as slow tenants.
pub fn drop_in(sys: &Path, dirs: &[PathBuf], always: bool) -> Result<Option<String>> {
    let mut devices = BTreeSet::new();
    for dir in dirs {
        let dev = match std::fs::metadata(dir) {
            Ok(m) => m.dev(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| dir.display().to_string()),
        };
        let dev = (libc::major(dev), libc::minor(dev));
        let Some(device) = throttle_device(sys, dev) else {
            bail!(
                "{} is on {}:{}, which is no block device: its I/O can't be capped",
                dir.display(),
                dev.0,
                dev.1
            );
        };
        if always || backing_disks(sys, dev).iter().any(|d| is_rotational(d)) {
            devices.insert(device);
        }
    }
    Ok((!devices.is_empty()).then(|| caps(&devices)))
}

fn caps(devices: &BTreeSet<String>) -> String {
    let mut out = String::from(
        "# Written by tools/install-keeper-check.sh for this host's disks: tenants' reads come\n\
         # first (docs/build-io-priority-design.md). Replaced by the next install.\n\
         [Service]\n",
    );
    for d in devices {
        for way in ["Read", "Write"] {
            let _ = writeln!(
                out,
                "IO{way}BandwidthMax=/dev/block/{d} {}",
                MAX_MIBPS << 20
            );
            let _ = writeln!(out, "IO{way}IOPSMax=/dev/block/{d} {MAX_IOPS}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sysfs in which the disk under `dir` is an array of one spinning (or not) disk.
    fn sys(dir: &Path, rotational: bool) -> PathBuf {
        let dev = std::fs::metadata(dir).unwrap().dev();
        let sys = dir.join("sys");
        let (array, disk) = (sys.join("devices/md3"), sys.join("devices/sda"));
        for d in [
            sys.join("dev/block"),
            array.join("slaves"),
            disk.join("queue"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(array.join("dev"), "9:3\n").unwrap();
        std::fs::write(disk.join("dev"), "8:0\n").unwrap();
        let spins = if rotational { "1\n" } else { "0\n" };
        std::fs::write(disk.join("queue/rotational"), spins).unwrap();
        let link = std::os::unix::fs::symlink::<PathBuf, PathBuf>;
        link(disk, array.join("slaves/sda")).unwrap();
        let name = format!("dev/block/{}:{}", libc::major(dev), libc::minor(dev));
        link(array, sys.join(name)).unwrap();
        sys
    }

    #[test]
    fn a_spinning_disk_is_capped_once_on_the_array() {
        let d = tempfile::tempdir().unwrap();
        let dirs = [d.path().into(), d.path().join("missing"), d.path().into()];
        let sys = sys(d.path(), true);
        let text = drop_in(&sys, &dirs, false).unwrap().unwrap();
        let set: Vec<_> = text.lines().filter(|l| l.starts_with("IO")).collect();
        assert_eq!(
            set,
            [
                "IOReadBandwidthMax=/dev/block/9:3 62914560",
                "IOReadIOPSMax=/dev/block/9:3 120",
                "IOWriteBandwidthMax=/dev/block/9:3 62914560",
                "IOWriteIOPSMax=/dev/block/9:3 120",
            ]
        );
    }

    #[test]
    fn other_disks_are_left_alone_and_an_unknown_one_is_told() {
        let d = tempfile::tempdir().unwrap();
        let dirs = [d.path().to_path_buf()];
        assert!(drop_in(&d.path().join("no-sys"), &dirs, false).is_err());
        let sys = sys(d.path(), false);
        assert_eq!(drop_in(&sys, &dirs, false).unwrap(), None);
        assert!(drop_in(&sys, &dirs, true).unwrap().is_some());
        assert_eq!(
            drop_in(&sys, &[d.path().join("missing")], true).unwrap(),
            None
        );
    }
}
