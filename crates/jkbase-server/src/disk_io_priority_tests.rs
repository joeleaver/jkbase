use super::*;
use std::os::unix::fs::symlink;

/// A sysfs + cgroupfs stand-in. `disk(..)` makes a whole disk with one partition, the
/// way the kernel nests them.
struct Fake {
    _dir: tempfile::TempDir,
    sys: PathBuf,
    cg: PathBuf,
}

impl Fake {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path().join("sys");
        let cg = dir.path().join("cgroup");
        std::fs::create_dir_all(sys.join("dev/block")).unwrap();
        for c in ["jkbase-build", "jkbase-runtime"] {
            std::fs::create_dir_all(cg.join(c)).unwrap();
            std::fs::write(cg.join(c).join("io.weight"), "default 100\n").unwrap();
        }
        std::fs::write(cg.join("io.cost.qos"), "").unwrap();
        Fake { _dir: dir, sys, cg }
    }

    /// `devices/<bus>/<name>` (`dev` = `majmin`, `queue/rotational`) with partition `<name><part>`.
    fn disk(&self, bus: &str, name: &str, part: &str, rotational: bool, majmin: &str) -> PathBuf {
        let d = self.sys.join("devices").join(bus).join(name);
        std::fs::create_dir_all(d.join("queue")).unwrap();
        std::fs::write(
            d.join("queue/rotational"),
            if rotational { "1\n" } else { "0\n" },
        )
        .unwrap();
        std::fs::write(d.join("dev"), format!("{majmin}\n")).unwrap();
        let p = d.join(format!("{name}{part}"));
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("partition"), "3\n").unwrap();
        p
    }

    fn dev_link(&self, majmin: &str, target: &Path) {
        symlink(target, self.sys.join("dev/block").join(majmin)).unwrap();
    }

    /// Prod: `/` (and `/var/jkbase`) on md3 = RAID1 of sda3 + sdb3, both HDDs on mq-deadline.
    fn prod(&self) {
        let a = self.disk("pci0/host0/block", "sda", "3", true, "8:0");
        let b = self.disk("pci0/host1/block", "sdb", "3", true, "8:16");
        let md = self.sys.join("devices/virtual/block/md3");
        std::fs::create_dir_all(md.join("slaves")).unwrap();
        std::fs::create_dir_all(md.join("queue")).unwrap();
        symlink(&a, md.join("slaves/sda3")).unwrap();
        symlink(&b, md.join("slaves/sdb3")).unwrap();
        self.dev_link("9:3", &md);
    }

    /// The fake `io.cost.qos` holds only the LAST write (cgroupfs keeps one line per device).
    fn qos(&self) -> String {
        std::fs::read_to_string(self.cg.join("io.cost.qos")).unwrap()
    }

    fn weight(&self, cg: &str) -> String {
        std::fs::read_to_string(self.cg.join(cg).join("io.weight")).unwrap()
    }
}

#[test]
fn prod_raid1_hdds_get_iocost_and_builds_get_the_low_weight() {
    let f = Fake::new();
    f.prod();
    // The ops cgroup's weight file appears with the dir on cgroupfs; fake it.
    std::fs::create_dir_all(f.cg.join(OPS_CGROUP)).unwrap();
    std::fs::write(f.cg.join(OPS_CGROUP).join("io.weight"), "default 100\n").unwrap();

    let r = provision(&f.sys, &f.cg, (9, 3), "jkbase-build", true);

    assert_eq!(
        r.iocost,
        ["sda", "sdb"],
        "both RAID1 members, found through md and partitions"
    );
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert_eq!(
        f.qos(),
        "8:16 enable=1",
        "only `enable` is written, per member disk"
    );
    assert_eq!(r.weighted, ["jkbase-build", OPS_CGROUP]);
    assert_eq!(f.weight("jkbase-build"), BUILD_IO_WEIGHT.to_string());
    assert_eq!(f.weight(OPS_CGROUP), BUILD_IO_WEIGHT.to_string());
    assert_eq!(
        f.weight("jkbase-runtime"),
        "default 100\n",
        "tenants keep the default"
    );
    assert_eq!(r.host_leaf, Some(f.cg.join("jkbase-build/_host")));
}

#[test]
fn ssd_and_nvme_are_left_alone_and_nothing_is_weighed() {
    let f = Fake::new();
    let p = f.disk("pci0/nvme/nvme0/block", "nvme0n1", "p2", false, "259:0");
    f.dev_link("259:2", &p);

    let r = provision(&f.sys, &f.cg, (259, 2), "jkbase-build", true);

    assert_eq!(r.skipped, ["nvme0n1"]);
    assert!(r.iocost.is_empty() && r.weighted.is_empty() && r.failures.is_empty());
    assert_eq!(f.qos(), "");
    assert_eq!(f.weight("jkbase-build"), "default 100\n");
    assert!(
        f.cg.join(OPS_CGROUP).is_dir(),
        "the ops cgroup exists either way"
    );
    assert_eq!(r.host_leaf, None, "no weight in force, so helpers stay plain children");
}

#[test]
fn a_disk_with_iocost_already_on_is_not_rewritten() {
    let f = Fake::new();
    let p = f.disk("pci0/host0/block", "sda", "1", true, "8:0");
    f.dev_link("8:1", &p);
    // An operator's own QoS: must survive untouched.
    let own = "8:0 enable=1 ctrl=user rpct=95.00 rlat=50000 wpct=95.00 wlat=200000 min=10.00 max=100.00\n";
    std::fs::write(f.cg.join("io.cost.qos"), own).unwrap();

    let r = provision(&f.sys, &f.cg, (8, 1), "jkbase-build", true);

    assert_eq!(r.iocost, ["sda"]);
    assert_eq!(f.qos(), own);
    assert_eq!(f.weight("jkbase-build"), BUILD_IO_WEIGHT.to_string());
}

#[test]
fn no_io_cost_leaves_the_disks_alone() {
    let f = Fake::new();
    f.prod();

    let r = provision(&f.sys, &f.cg, (9, 3), "jkbase-build", false);

    assert!(r.iocost.is_empty() && r.weighted.is_empty());
    assert_eq!(f.qos(), "");
    assert_eq!(f.weight("jkbase-build"), "default 100\n");
    assert_eq!(r.host_leaf, None);
}

#[test]
fn a_refused_enable_is_reported_and_nothing_is_weighed() {
    let f = Fake::new();
    let p = f.disk("pci0/host0/block", "sda", "1", true, "8:0");
    f.dev_link("8:1", &p);
    // A directory where io.cost.qos should be: the write fails, as on a kernel without iocost.
    std::fs::remove_file(f.cg.join("io.cost.qos")).unwrap();
    std::fs::create_dir(f.cg.join("io.cost.qos")).unwrap();

    let r = provision(&f.sys, &f.cg, (8, 1), "jkbase-build", true);

    assert!(r.iocost.is_empty());
    assert_eq!(r.failures.len(), 1, "{:?}", r.failures);
    assert!(r.failures[0].starts_with("sda (8:0): "), "{:?}", r.failures);
    assert_eq!(f.weight("jkbase-build"), "default 100\n");
    assert_eq!(r.host_leaf, None);
}

#[test]
fn an_unknown_device_or_missing_build_parent_does_nothing() {
    let f = Fake::new();
    assert!(backing_disks(&f.sys, (1, 2)).is_empty());
    std::fs::remove_dir_all(f.cg.join("jkbase-build")).unwrap();
    let r = provision(&f.sys, &f.cg, (1, 2), "jkbase-build", true);
    assert_eq!(r.host_leaf, None, "no build cgroup, no host leaf");
    assert!(r.failures.is_empty());
}

#[test]
fn a_slave_loop_is_bounded() {
    let f = Fake::new();
    let md = f.sys.join("devices/virtual/block/md9");
    std::fs::create_dir_all(md.join("slaves")).unwrap();
    symlink(&md, md.join("slaves/md9")).unwrap();
    f.dev_link("9:9", &md);
    assert!(backing_disks(&f.sys, (9, 9)).is_empty());
}

#[test]
fn qos_lines_are_matched_by_device_and_enable() {
    let qos = "8:16 enable=0 ctrl=auto rpct=0.00\n8:0 enable=1 ctrl=auto rpct=0.00\n";
    assert!(qos_enabled(qos, "8:0"));
    assert!(!qos_enabled(qos, "8:16"), "listed but disabled");
    assert!(!qos_enabled(qos, "8:1"), "a prefix of 8:16 is not 8:1");
    assert!(!qos_enabled("", "8:0"));
}

/// On-box, against the real kernel: `JKB_IO_DATA_DIR=<dir on a rotational disk> <testbin>
/// --ignored onbox_provisions_iocost`, as root. CHANGES THE HOST: that disk's members get
/// iocost and jkbase-build / jkbase-ops the low weight, as a real server start would. Skips
/// without the variable (so `tools/dev test` leaves the box alone).
#[test]
#[ignore]
fn onbox_provisions_iocost_and_routes_build_subprocesses() {
    use std::os::unix::fs::MetadataExt;
    let Some(dir) = std::env::var_os("JKB_IO_DATA_DIR") else {
        eprintln!("skipping: set JKB_IO_DATA_DIR to a dir on a rotational disk");
        return;
    };
    let dev = std::fs::metadata(&dir).unwrap().dev();
    let cg = Path::new("/sys/fs/cgroup");
    let r = provision(
        Path::new("/sys"),
        cg,
        (libc::major(dev), libc::minor(dev)),
        "jkbase-build",
        true,
    );
    eprintln!("{r:?}");
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert!(!r.iocost.is_empty(), "no rotational disk under {dir:?}");
    let qos = std::fs::read_to_string(cg.join("io.cost.qos")).unwrap();
    for d in &r.iocost {
        let majmin = std::fs::read_to_string(format!("/sys/block/{d}/dev")).unwrap();
        assert!(qos_enabled(&qos, majmin.trim()), "{d}: {qos}");
    }
    for c in ["jkbase-build", OPS_CGROUP] {
        let w = std::fs::read_to_string(cg.join(c).join("io.weight")).unwrap();
        assert_eq!(w.trim(), format!("default {BUILD_IO_WEIGHT}"), "{c}");
    }
    // A host subprocess placed through the leaf really runs in it.
    let leaf = r.host_leaf.expect("build parent exists");
    let out = jkbase_orch::host_io::command_in("cat", Some(&leaf))
        .unwrap()
        .arg("/proc/self/cgroup")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "0::/jkbase-build/_host"
    );
}
