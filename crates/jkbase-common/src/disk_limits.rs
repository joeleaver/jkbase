//! What low-priority work may ask of a spinning disk, and which device to say it of
//! (`docs/build-io-priority-design.md`): the server caps builds with it, and the backup keeper
//! itself and its check VM. Weights and I/O classes do nothing on md arrays; a hard cap does.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Bandwidth, each direction, in MiB/s.
pub const MAX_MIBPS: u64 = 60;
/// Requests a second, each direction.
pub const MAX_IOPS: u64 = 120;
/// Bound on md-over-dm-over-… nesting while resolving the backing disks.
const MAX_STACK_DEPTH: usize = 8;

/// The `maj:min` `io.max` takes for block device `maj:min`: the device itself, or the disk a
/// partition belongs to (blk-throttle refuses partitions). For md or dm that is the md/dm
/// device, never its members.
pub fn throttle_device(sys: &Path, (maj, min): (u32, u32)) -> Option<String> {
    let top = std::fs::canonicalize(sys.join(format!("dev/block/{maj}:{min}"))).ok()?;
    let disk = if top.join("partition").is_file() {
        top.parent()?.to_path_buf()
    } else {
        top
    };
    dev_number(&disk)
}

/// The whole disks (sysfs device dirs) under block device `maj:min`, following md/dm
/// `slaves/` down and partitions up. Empty if sysfs doesn't know the device.
pub fn backing_disks(sys: &Path, (maj, min): (u32, u32)) -> Vec<PathBuf> {
    let mut out = BTreeSet::new();
    if let Ok(top) = std::fs::canonicalize(sys.join(format!("dev/block/{maj}:{min}"))) {
        collect_disks(&top, 0, &mut out);
    }
    out.into_iter().collect()
}

fn collect_disks(dev: &Path, depth: usize, out: &mut BTreeSet<PathBuf>) {
    if depth > MAX_STACK_DEPTH {
        return;
    }
    let slaves: Vec<PathBuf> = std::fs::read_dir(dev.join("slaves"))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| std::fs::canonicalize(e.path()).ok())
                .collect()
        })
        .unwrap_or_default();
    if !slaves.is_empty() {
        for s in slaves {
            collect_disks(&s, depth + 1, out);
        }
    } else if dev.join("partition").is_file() {
        // A partition's sysfs dir sits inside its disk's.
        if let Some(disk) = dev.parent() {
            collect_disks(disk, depth + 1, out);
        }
    } else if dev.join("queue").is_dir() {
        out.insert(dev.to_path_buf());
    }
}

pub fn is_rotational(disk: &Path) -> bool {
    std::fs::read_to_string(disk.join("queue/rotational")).is_ok_and(|s| s.trim() == "1")
}

/// A block device's `maj:min`, from its sysfs `dev` file.
fn dev_number(dev: &Path) -> Option<String> {
    let s = std::fs::read_to_string(dev.join("dev")).ok()?;
    let s = s.trim();
    let (maj, min) = s.split_once(':')?;
    (maj.parse::<u32>().is_ok() && min.parse::<u32>().is_ok()).then(|| s.to_string())
}
