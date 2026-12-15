//! Builds yield the disk to tenants: a hard `io.max` cap on build and ops I/O.
//!
//! On a spinning disk a build (or a toolchain rebake, or the deploy's own `cargo build`) can
//! queue enough I/O to hold a tenant's cold read for seconds: 13 s to the first byte of an image
//! on prod, 2026-12-14. Nothing told the disk a build is less urgent than a tenant.
//!
//! The fix is blk-throttle: `io.max` on the build cgroup parent and on [`OPS_CGROUP`], for the
//! block device the data dir's filesystem sits on. Why a cap and not a weight
//! (`docs/build-io-priority-design.md` §3–4 has the numbers):
//! - blk-iocost (`io.weight`) can't be enabled on md (bio-based, EOPNOTSUPP), only on its member
//!   disks. On prod's RAID1, which has a write-intent bitmap, md hands every write to its single
//!   `raid1d` thread, which submits to the members. iocost then puts `raid1d` to sleep on the
//!   build's small budget, and every tenant and host write queued behind it waits: under a
//!   hostile build, host fsync p99 went 1.06 s → 4.5 s.
//! - blk-throttle works on the md device itself and holds the build's bios in the throttle
//!   queue at submission to md, before md (and `raid1d`) ever sees them. Nothing of anyone
//!   else's waits behind a throttled build bio. Measured on a bitmap RAID1 emulation under a
//!   hostile build: tenant read p99 114 → 24 ms, fsync p99 1060 → 436 ms.
//!
//! The cost is that the cap is not work-conserving: builds are held to it even on an idle disk.
//! Both caps are flags (`--build-io-max-mibps`, `--build-io-max-iops`); 0 lifts one.
//!
//! What holds against a hostile build: the cap sits on the PARENT, so it bounds the whole
//! subtree's I/O however many VMs, threads or queues a build spreads across. Leaves can't lift
//! it: blk-throttle is hierarchical, cgroupfs isn't in the jail, and the jailed VMM is
//! unprivileged. Writes go through the page cache (Firecracker's `Unsafe` cache) and are
//! charged to the dirtying cgroup by cgroup writeback, so they are capped at writeback.
//! And one build can't hold the others: `io` is delegated below the parent, so each build is
//! its own throttle group and the parent dispatches from them round-robin (undelegated, the
//! subtree is one FIFO, and a hostile build's backlog would queue every other build behind it).
//! That holds for the host's helpers too: each build's run in its own leaf, a sibling of the
//! VMs' ([`jkbase_orch::host_io::BuildIo`]).
//!
//! The members are NEVER capped: a cap there would throttle `raid1d` again (the bitmap case),
//! which is the inversion this avoids.
//!
//! At startup this:
//! 1. resolves the data dir's block device to the one `io.max` takes (a partition → its disk;
//!    on prod `/var/jkbase` is on `md3`, 9:3), and finds the whole disks under it (through md/dm
//!    `slaves/` and partitions) to tell whether any is ROTATIONAL. SSD/NVMe hosts are left
//!    alone: they don't stall like this.
//! 2. writes the caps to `io.max` on the build parent and [`OPS_CGROUP`], and reads them back.
//!    With both caps 0, it clears a cap an earlier start left (`max`), so the flags back it out;
//!    a cap of ours left on another device is cleared either way. Then it delegates `io` below
//!    the build parent (`+io` in its `cgroup.subtree_control`).
//! 3. creates [`OPS_CGROUP`], where `tools/deploy-server.sh` and `tools/rebake-toolchains.sh`
//!    put themselves: it is NOT under the build parent, whose every leaf the build reaper kills
//!    at each start and stop (it would kill the deploy that restarted the server).
//! 4. names the build parent as where each build's host subprocesses (mkfs, cp, debugfs, …;
//!    [`jkbase_orch::host_io`]) get their own leaf, `_host-<build>-<n>`, when the build cap is
//!    in force.
//!
//! Delegation is never undone: a later start that lifts the cap leaves `+io` in the parent's
//! `subtree_control`. Harmless — with no cap on the parent, the children's empty `io.max`
//! limits nothing.
//!
//! Best-effort and loud, like the build cgroup itself: a host that refuses logs why and runs as
//! before.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use tracing::{info, warn};

/// Default cap on build and ops bandwidth, each direction (`--build-io-max-mibps`).
pub(crate) const DEFAULT_MAX_MIBPS: u64 = 60;
/// Default cap on build and ops IOPS, each direction (`--build-io-max-iops`).
pub(crate) const DEFAULT_MAX_IOPS: u64 = 120;
/// Root-level cgroup for operator jobs that write in bulk (deploy compile, toolchain rebake).
pub(crate) const OPS_CGROUP: &str = "jkbase-ops";
/// Bound on md-over-dm-over-… nesting while resolving the backing disks.
const MAX_STACK_DEPTH: usize = 8;
const MIB: u64 = 1024 * 1024;

/// The caps for one cgroup on one device; 0 = uncapped (`max`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Caps {
    /// MiB/s, applied to reads and writes alike.
    pub mibps: u64,
    /// IOs/s, applied to reads and writes alike.
    pub iops: u64,
}

impl Caps {
    pub(crate) const NONE: Caps = Caps { mibps: 0, iops: 0 };

    fn is_uncapped(self) -> bool {
        self == Caps::NONE
    }

    /// The `io.max` line for `majmin`, keys in the order the kernel prints them.
    fn line(self, majmin: &str) -> String {
        let v = |n: u64| {
            if n == 0 {
                "max".to_string()
            } else {
                n.to_string()
            }
        };
        let bps = v(self.mibps.saturating_mul(MIB));
        let iops = v(self.iops);
        format!("{majmin} rbps={bps} wbps={bps} riops={iops} wiops={iops}")
    }
}

/// What startup did, for the boot log and the tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// The `maj:min` the caps are written for (the data dir's disk or md/dm device).
    pub device: Option<String>,
    /// Rotational disks under it.
    pub rotational: Vec<String>,
    /// Disks under it that are not rotational.
    pub skipped: Vec<String>,
    /// Cgroups now capped on `device`.
    pub capped: Vec<String>,
    /// Cgroups whose earlier cap was cleared.
    pub cleared: Vec<String>,
    /// `io` is delegated below the build parent: each build is its own throttle group.
    pub delegated: bool,
    /// What failed (already logged at WARN).
    pub failures: Vec<String>,
    /// The parent each build's host-work leaf is made under (the build parent), when the build
    /// cap holds.
    pub host_parent: Option<PathBuf>,
}

/// Startup entry point on the real host.
pub(crate) fn provision_host(data_dir: &Path, cgroup_mount: &Path, build_parent: &str, caps: Caps) {
    use std::os::unix::fs::MetadataExt;
    let dev = match std::fs::metadata(data_dir) {
        Ok(m) => m.dev(),
        Err(e) => {
            warn!(error = %e, data_dir = %data_dir.display(), "disk I/O priority: cannot stat the data dir; builds keep the tenants' disk priority");
            return;
        }
    };
    let report = provision(
        Path::new("/sys"),
        cgroup_mount,
        (libc::major(dev), libc::minor(dev)),
        build_parent,
        caps,
    );
    if let Some(parent) = &report.host_parent
        && !jkbase_orch::host_io::set_build_io_parent(parent.clone())
    {
        warn!(parent = %parent.display(), "disk I/O priority: build I/O cgroup was already set elsewhere");
    }
    info!(
        ?caps,
        ?report,
        "disk I/O priority provisioned (builds capped)"
    );
}

/// [`provision_host`] against explicit `sys` and cgroup roots and the data dir's `maj:min`.
pub(crate) fn provision(
    sys: &Path,
    cgroup_mount: &Path,
    dev: (u32, u32),
    build_parent: &str,
    caps: Caps,
) -> Report {
    let mut report = Report::default();

    for disk in backing_disks(sys, dev) {
        let name = file_name(&disk);
        if is_rotational(&disk) {
            report.rotational.push(name);
        } else {
            report.skipped.push(name);
        }
    }
    report.device = throttle_device(sys, dev);

    // Children only get `io.*` files if the root delegates io (systemd normally does).
    // A refusal is only logged: the `io.max` write below then fails with the real error.
    if let Err(e) = std::fs::write(cgroup_mount.join("cgroup.subtree_control"), "+io") {
        warn!("disk I/O priority: enabling +io at the cgroup root: {e}");
    }
    let ops = cgroup_mount.join(OPS_CGROUP);
    if let Err(e) = std::fs::create_dir_all(&ops) {
        fail(&mut report, format!("create {}: {e}", ops.display()));
    }
    let build = cgroup_mount.join(build_parent);

    let Some(majmin) = report.device.clone() else {
        // btrfs, ZFS, overlayfs, tmpfs: `st_dev` is anonymous, so there is no device to cap.
        fail(
            &mut report,
            format!(
                "the data dir's device {}:{} is not a block device; builds are NOT capped",
                dev.0, dev.1
            ),
        );
        return report;
    };
    let want = if report.rotational.is_empty() {
        Caps::NONE
    } else {
        caps
    };
    for cg in [&build, &ops] {
        if !cg.is_dir() {
            continue;
        }
        let name = file_name(cg);
        // A cap an earlier start wrote for another device (the data dir moved, an md was
        // renumbered) would otherwise stay for good.
        for stale in stale_devices(cg, &majmin) {
            match set_cap(cg, &stale, Caps::NONE) {
                Ok(()) => report.cleared.push(format!("{name} {stale}")),
                Err(e) => fail(&mut report, format!("{} {stale}: {e}", cg.display())),
            }
        }
        if want.is_uncapped() {
            // Only touch a cgroup an earlier start capped: on an SSD host or one without the
            // io controller the write would just fail, for nothing.
            if read_cap(cg, &majmin).is_some_and(|c| !c.is_uncapped()) {
                match set_cap(cg, &majmin, want) {
                    Ok(()) => report.cleared.push(name),
                    Err(e) => fail(&mut report, format!("{}: {e}", cg.display())),
                }
            }
            continue;
        }
        match set_cap(cg, &majmin, want) {
            Ok(()) => report.capped.push(name),
            Err(e) => fail(&mut report, format!("{}: {e}", cg.display())),
        }
    }
    // Delegate io below the build parent, so each build VM and each build's host-work leaf is
    // its own throttle group.
    // Undelegated, the whole subtree is ONE group, and blk-throttle holds a group's bios in one
    // FIFO per direction: a hostile build's dirty backlog, draining at the cap, would hold every
    // other build's writes (and the host's mkfs/cp/fsync for them) behind it for minutes. With
    // children, the parent's cap still bounds the total and it dispatches from its children
    // round-robin. Leaves get `io.*` files then, but only root can write them: cgroupfs isn't
    // in the jail.
    if report.capped.contains(&file_name(&build)) {
        match std::fs::write(build.join("cgroup.subtree_control"), "+io") {
            Ok(()) => report.delegated = true,
            Err(e) => fail(
                &mut report,
                format!(
                    "delegating io below {}: {e}; one build's backlog can hold the others'",
                    build.display()
                ),
            ),
        }
    }
    // Host subprocesses only move to build leaves when that buys something: the build cap is
    // in force. Otherwise they stay plain children, and the fail-closed join can't fail a build
    // for no benefit. (Without delegation they still go: the cap holds, only one FIFO.)
    if report.capped.contains(&file_name(&build)) {
        report.host_parent = Some(build);
    }
    report
}

fn fail(report: &mut Report, what: String) {
    warn!("disk I/O priority: {what}");
    report.failures.push(what);
}

/// The `maj:min` `io.max` takes for block device `maj:min`: the device itself, or the disk a
/// partition belongs to (blk-throttle refuses partitions). For md or dm that is the md/dm
/// device, never its members.
pub(crate) fn throttle_device(sys: &Path, (maj, min): (u32, u32)) -> Option<String> {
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
pub(crate) fn backing_disks(sys: &Path, (maj, min): (u32, u32)) -> Vec<PathBuf> {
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

fn is_rotational(disk: &Path) -> bool {
    std::fs::read_to_string(disk.join("queue/rotational")).is_ok_and(|s| s.trim() == "1")
}

/// A block device's `maj:min`, from its sysfs `dev` file.
fn dev_number(dev: &Path) -> Option<String> {
    let s = std::fs::read_to_string(dev.join("dev")).ok()?;
    let s = s.trim();
    let (maj, min) = s.split_once(':')?;
    (maj.parse::<u32>().is_ok() && min.parse::<u32>().is_ok()).then(|| s.to_string())
}

/// A cgroup's cap on `majmin`, from `io.max`. `None` if the file can't be read or the line
/// isn't one this module writes.
fn read_cap(cgroup: &Path, majmin: &str) -> Option<Caps> {
    let s = std::fs::read_to_string(cgroup.join("io.max")).ok()?;
    parse_cap(&s, majmin)
}

/// `io.max` has one line per capped device; a device with no line is uncapped. Only the
/// symmetric, whole-MiB caps this module writes parse: anything else is `None` ("not ours"),
/// so it is overwritten rather than trusted.
fn parse_cap(io_max: &str, majmin: &str) -> Option<Caps> {
    let Some(line) = io_max
        .lines()
        .find(|l| l.split_whitespace().next() == Some(majmin))
    else {
        return Some(Caps::NONE);
    };
    let mut got = BTreeMap::new();
    for kv in line.split_whitespace().skip(1) {
        let (k, v) = kv.split_once('=')?;
        let n = if v == "max" {
            0
        } else {
            v.parse::<u64>().ok()?
        };
        got.insert(k, n);
    }
    let (rbps, wbps) = (*got.get("rbps")?, *got.get("wbps")?);
    let (riops, wiops) = (*got.get("riops")?, *got.get("wiops")?);
    (rbps == wbps && riops == wiops && rbps % MIB == 0).then_some(Caps {
        mibps: rbps / MIB,
        iops: riops,
    })
}

/// Devices other than `majmin` that a cgroup's `io.max` holds a cap of ours for. A line in
/// another shape is an operator's: left alone.
fn stale_devices(cgroup: &Path, majmin: &str) -> Vec<String> {
    let Ok(s) = std::fs::read_to_string(cgroup.join("io.max")) else {
        return Vec::new();
    };
    s.lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|dev| *dev != majmin)
        .filter(|dev| parse_cap(&s, dev).is_some_and(|c| !c.is_uncapped()))
        .map(str::to_string)
        .collect()
}

/// Write `caps` for `majmin` to a cgroup's `io.max` and read it back.
fn set_cap(cgroup: &Path, majmin: &str, caps: Caps) -> Result<(), String> {
    let line = caps.line(majmin);
    std::fs::write(cgroup.join("io.max"), &line).map_err(|e| format!("write io.max: {e}"))?;
    match read_cap(cgroup, majmin) {
        Some(got) if got == caps => Ok(()),
        _ => Err(format!(
            "io.max does not read back {line:?}: {:?}",
            std::fs::read_to_string(cgroup.join("io.max")).unwrap_or_default()
        )),
    }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "disk_io_priority_tests.rs"]
mod tests;
