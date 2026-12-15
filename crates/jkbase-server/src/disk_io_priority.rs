//! Builds yield the disk to tenants: blk-iocost + a low `io.weight` for build and ops I/O.
//!
//! On a spinning disk a build (or a toolchain rebake, or the deploy's own `cargo build`) can
//! queue enough I/O to hold a tenant's cold read for seconds: 13 s to the first byte of an image
//! on prod, 2026-12-14. Nothing told the disk a build is less urgent than a tenant: the io
//! controller was on, but `io.weight` only means something to a cgroup-aware controller, and
//! prod's disks ran plain mq-deadline with iocost off.
//!
//! blk-iocost is that controller. It prices every bio with a device cost model (random I/O on
//! an HDD costs ~100× sequential), gives each cgroup a share of the device's capacity by
//! hierarchical `io.weight`, and throttles at SUBMISSION, before a bio reaches the scheduler.
//! That is what holds against a hostile build: however many VMs, threads or queues it spreads
//! across, the build subtree's issue rate is bounded by its parent's weight while tenants are
//! reading, and whatever share the tenants leave unused goes to the build (work-conserving: an
//! idle disk is all the build's). bfq was measured too and rejected: it helps a well-behaved build but a build
//! spread over many queues got a WORSE tail than mq-deadline (`docs/build-io-priority-design.md`
//! §3, which has the numbers).
//!
//! At startup this:
//! 1. finds the whole disks under the data dir's filesystem (through md/dm `slaves/` and
//!    partitions; on prod `md3` → `sda3`/`sdb3` → `sda`, `sdb`) and enables iocost on each
//!    ROTATIONAL one (`<maj:min> enable=1` in the root's `io.cost.qos`, the kernel's built-in
//!    model and QoS for the device class). SSD/NVMe are left alone: they don't stall like this.
//! 2. sets `io.weight` = [`BUILD_IO_WEIGHT`] on the build cgroup parent and on [`OPS_CGROUP`],
//!    against the default 100 of every sibling (`jkbase-runtime`, `system.slice`, …). Leaves
//!    can't raise it: cgroupfs isn't in a jail, and the jailed VMM is unprivileged.
//! 3. creates [`OPS_CGROUP`], where `tools/deploy-server.sh` and `tools/rebake-toolchains.sh`
//!    put themselves: it is NOT under the build parent, whose every leaf the build reaper kills
//!    at each start and stop (it would kill the deploy that restarted the server).
//! 4. names `<build parent>/_host` as the cgroup for the host's own build subprocesses (mkfs,
//!    cp, debugfs, …; [`jkbase_orch::host_io`]).
//!
//! I/O attribution survives md RAID1 (member bios carry the issuer's cgroup) and page-cache
//! writeback (cgroup writeback charges the dirtying cgroup), both checked on the emulation.
//!
//! Best-effort and loud, like the build cgroup itself: a host that refuses logs why and runs as
//! before. `--no-io-cost` skips step 1, for an operator who has to back iocost out
//! (`echo "8:0 enable=0" > /sys/fs/cgroup/io.cost.qos`) and keep it out across restarts.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use tracing::{info, warn};

/// `io.weight` for build and ops I/O; everything else keeps the default 100. With a tenant
/// reading and builds busy, builds get ~10/110 of the disk; alone, they get all of it.
pub(crate) const BUILD_IO_WEIGHT: u32 = 10;
/// Root-level cgroup for operator jobs that write in bulk (deploy compile, toolchain rebake).
pub(crate) const OPS_CGROUP: &str = "jkbase-ops";
/// Bound on md-over-dm-over-… nesting while resolving the backing disks.
const MAX_STACK_DEPTH: usize = 8;

/// What startup did, for the boot log and the tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// Rotational disks under the data dir with iocost on (`sda`, …).
    pub iocost: Vec<String>,
    /// Disks left alone because they are not rotational.
    pub skipped: Vec<String>,
    /// Cgroups whose `io.weight` was set.
    pub weighted: Vec<String>,
    /// What failed (already logged at WARN).
    pub failures: Vec<String>,
    /// Where the host's build subprocesses go (`<build parent>/_host`), if the parent exists.
    pub host_leaf: Option<PathBuf>,
}

/// Startup entry point on the real host.
pub(crate) fn provision_host(
    data_dir: &Path,
    cgroup_mount: &Path,
    build_parent: &str,
    enable_iocost: bool,
) {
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
        enable_iocost,
    );
    if let Some(leaf) = &report.host_leaf
        && !jkbase_orch::host_io::set_build_io_cgroup(leaf.clone())
    {
        warn!(leaf = %leaf.display(), "disk I/O priority: build I/O cgroup was already set elsewhere");
    }
    info!(
        ?report,
        "disk I/O priority provisioned (builds yield to tenants)"
    );
}

/// [`provision_host`] against explicit `sys` and cgroup roots and the data dir's `maj:min`.
pub(crate) fn provision(
    sys: &Path,
    cgroup_mount: &Path,
    dev: (u32, u32),
    build_parent: &str,
    enable_iocost: bool,
) -> Report {
    let mut report = Report::default();

    for disk in backing_disks(sys, dev) {
        let name = file_name(&disk);
        if !is_rotational(&disk) {
            report.skipped.push(name);
            continue;
        }
        let Some(majmin) = dev_number(&disk) else {
            fail(&mut report, format!("{name}: no readable dev number"));
            continue;
        };
        if !enable_iocost {
            if iocost_enabled(cgroup_mount, &majmin) {
                report.iocost.push(name);
            }
            continue;
        }
        match ensure_iocost(cgroup_mount, &majmin) {
            Ok(()) => report.iocost.push(name),
            Err(e) => fail(&mut report, format!("{name} ({majmin}): {e}")),
        }
    }

    // Children only get `io.*` files if the root delegates io (systemd normally does).
    // A refusal is only logged: an `io.weight` write below then fails with the real error.
    if let Err(e) = std::fs::write(cgroup_mount.join("cgroup.subtree_control"), "+io") {
        warn!("disk I/O priority: enabling +io at the cgroup root: {e}");
    }
    let ops = cgroup_mount.join(OPS_CGROUP);
    if let Err(e) = std::fs::create_dir_all(&ops) {
        fail(&mut report, format!("create {}: {e}", ops.display()));
    }
    let build = cgroup_mount.join(build_parent);
    // A weight only means something on a disk iocost governs.
    if !report.iocost.is_empty() {
        for cg in [&build, &ops] {
            match set_weight(cg, BUILD_IO_WEIGHT) {
                Ok(()) => report.weighted.push(file_name(cg)),
                Err(e) => fail(&mut report, format!("{}: {e}", cg.display())),
            }
        }
    }
    // Host subprocesses only move to the build leaf when that buys something: the build weight
    // is in force. Otherwise (SSD host, --no-io-cost, no io controller) they stay plain
    // children, and the fail-closed join can't fail a build for no benefit.
    if report.weighted.contains(&file_name(&build)) {
        report.host_leaf = Some(build.join(jkbase_orch::host_io::HOST_LEAF));
    }
    report
}

fn fail(report: &mut Report, what: String) {
    warn!("disk I/O priority: {what}");
    report.failures.push(what);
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

/// A whole disk's `maj:min`, from its sysfs `dev` file.
fn dev_number(disk: &Path) -> Option<String> {
    let s = std::fs::read_to_string(disk.join("dev")).ok()?;
    let s = s.trim();
    let (maj, min) = s.split_once(':')?;
    (maj.parse::<u32>().is_ok() && min.parse::<u32>().is_ok()).then(|| s.to_string())
}

/// Is iocost on for `majmin`? `io.cost.qos` lists one line per configured device.
fn iocost_enabled(cgroup_mount: &Path, majmin: &str) -> bool {
    std::fs::read_to_string(cgroup_mount.join("io.cost.qos")).is_ok_and(|s| qos_enabled(&s, majmin))
}

fn qos_enabled(qos: &str, majmin: &str) -> bool {
    qos.lines().any(|l| {
        let mut f = l.split_whitespace();
        f.next() == Some(majmin) && f.any(|kv| kv == "enable=1")
    })
}

/// Turn iocost on for `majmin` unless it already is, then read it back. Only `enable` is
/// written: the kernel keeps an operator's own model/QoS if one was set (`ctrl=user`), and
/// otherwise uses its built-in parameters for the device class (`ctrl=auto`).
fn ensure_iocost(cgroup_mount: &Path, majmin: &str) -> Result<(), String> {
    if iocost_enabled(cgroup_mount, majmin) {
        return Ok(());
    }
    let path = cgroup_mount.join("io.cost.qos");
    std::fs::write(&path, format!("{majmin} enable=1"))
        .map_err(|e| format!("cannot enable iocost: {e}"))?;
    if iocost_enabled(cgroup_mount, majmin) {
        Ok(())
    } else {
        Err("io.cost.qos does not show enable=1 after enabling".into())
    }
}

/// Set a cgroup's default `io.weight` and read it back (`default N`).
fn set_weight(cgroup: &Path, weight: u32) -> Result<(), String> {
    let path = cgroup.join("io.weight");
    std::fs::write(&path, weight.to_string()).map_err(|e| format!("write io.weight: {e}"))?;
    let back = std::fs::read_to_string(&path).map_err(|e| format!("read io.weight: {e}"))?;
    let got = back
        .lines()
        .find_map(|l| l.strip_prefix("default "))
        .unwrap_or(back.trim());
    if got.trim() == weight.to_string() {
        Ok(())
    } else {
        Err(format!("io.weight reads {back:?}, wanted {weight}"))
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
