use super::*;
use std::os::unix::fs::symlink;

const CAPS: Caps = Caps {
    mibps: DEFAULT_MAX_MIBPS,
    iops: DEFAULT_MAX_IOPS,
};

/// A sysfs + cgroupfs stand-in. `disk(..)` makes a whole disk with one partition, the
/// way the kernel nests them. Its `io.max` files hold only the LAST write, as a single-device
/// cgroupfs would show it.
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
            std::fs::write(cg.join(c).join("io.max"), "").unwrap();
        }
        Fake { _dir: dir, sys, cg }
    }

    /// `devices/<bus>/<name>` (`dev` = `majmin`, `queue/rotational`) with partition
    /// `<name><part>` (`dev` = `part_majmin`).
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
        let (maj, min) = majmin.split_once(':').unwrap();
        let min: u32 = min.parse().unwrap();
        std::fs::write(p.join("dev"), format!("{maj}:{}\n", min + 1)).unwrap();
        p
    }

    fn dev_link(&self, majmin: &str, target: &Path) {
        symlink(target, self.sys.join("dev/block").join(majmin)).unwrap();
    }

    /// Prod: `/` (and `/var/jkbase`) on md3 = RAID1 of sda3 + sdb3, both HDDs.
    fn prod(&self) {
        let a = self.disk("pci0/host0/block", "sda", "3", true, "8:0");
        let b = self.disk("pci0/host1/block", "sdb", "3", true, "8:16");
        let md = self.sys.join("devices/virtual/block/md3");
        std::fs::create_dir_all(md.join("slaves")).unwrap();
        std::fs::create_dir_all(md.join("queue")).unwrap();
        std::fs::write(md.join("dev"), "9:3\n").unwrap();
        symlink(&a, md.join("slaves/sda3")).unwrap();
        symlink(&b, md.join("slaves/sdb3")).unwrap();
        self.dev_link("9:3", &md);
    }

    /// The ops cgroup's `io.max` appears with the dir on cgroupfs; fake it.
    fn ops(&self) {
        std::fs::create_dir_all(self.cg.join(OPS_CGROUP)).unwrap();
        std::fs::write(self.cg.join(OPS_CGROUP).join("io.max"), "").unwrap();
    }

    fn io_max(&self, cg: &str) -> String {
        std::fs::read_to_string(self.cg.join(cg).join("io.max")).unwrap()
    }
}

#[test]
fn prod_raid1_caps_builds_and_ops_on_md_not_its_members() {
    let f = Fake::new();
    f.prod();
    f.ops();

    let r = provision(&f.sys, &f.cg, (9, 3), "jkbase-build", CAPS);

    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert_eq!(
        r.rotational,
        ["sda", "sdb"],
        "found through md and partitions"
    );
    assert_eq!(
        r.device.as_deref(),
        Some("9:3"),
        "md itself: a member cap would throttle raid1d"
    );
    assert_eq!(r.capped, ["jkbase-build", OPS_CGROUP]);
    let want = "9:3 rbps=62914560 wbps=62914560 riops=120 wiops=120";
    assert_eq!(f.io_max("jkbase-build"), want);
    assert_eq!(f.io_max(OPS_CGROUP), want);
    assert_eq!(f.io_max("jkbase-runtime"), "", "tenants stay uncapped");
    assert_eq!(r.host_parent, Some(f.cg.join("jkbase-build")));
    assert!(r.delegated);
    assert_eq!(
        std::fs::read_to_string(f.cg.join("jkbase-build/cgroup.subtree_control")).unwrap(),
        "+io",
        "each build its own throttle group, not one shared FIFO"
    );
}

#[test]
fn an_md_partition_is_capped_on_the_md_device() {
    let f = Fake::new();
    f.prod();
    let p = f.sys.join("devices/virtual/block/md3/md3p1");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(p.join("partition"), "1\n").unwrap();
    std::fs::write(p.join("dev"), "259:7\n").unwrap();
    f.dev_link("259:7", &p);

    let r = provision(&f.sys, &f.cg, (259, 7), "jkbase-build", CAPS);

    assert_eq!(r.device.as_deref(), Some("9:3"));
    assert_eq!(r.rotational, ["sda", "sdb"]);
}

#[test]
fn a_refused_delegation_is_reported_and_the_cap_still_holds() {
    let f = Fake::new();
    f.prod();
    std::fs::create_dir(f.cg.join("jkbase-build/cgroup.subtree_control")).unwrap();

    let r = provision(&f.sys, &f.cg, (9, 3), "jkbase-build", CAPS);

    assert!(!r.delegated);
    assert!(
        r.failures.iter().any(|e| e.contains("delegating io")),
        "{:?}",
        r.failures
    );
    assert!(
        r.capped.contains(&"jkbase-build".to_string()),
        "tenants stay protected"
    );
}

#[test]
fn a_cap_of_ours_on_another_device_is_cleared() {
    let f = Fake::new();
    f.prod();
    // An earlier start, with the data dir on another device.
    std::fs::write(
        f.cg.join("jkbase-build/io.max"),
        "8:32 rbps=62914560 wbps=62914560 riops=120 wiops=120\n",
    )
    .unwrap();
    let r = provision(&f.sys, &f.cg, (9, 3), "jkbase-build", CAPS);
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert_eq!(r.cleared, ["jkbase-build 8:32"]);
    assert_eq!(r.capped, ["jkbase-build", OPS_CGROUP]);

    // An operator's own line (not our shape) is left alone.
    std::fs::write(
        f.cg.join("jkbase-build/io.max"),
        "8:32 rbps=max wbps=1000 riops=max wiops=max\n",
    )
    .unwrap();
    assert!(stale_devices(&f.cg.join("jkbase-build"), "9:3").is_empty());
}

#[test]
fn a_partition_is_capped_on_its_whole_disk() {
    let f = Fake::new();
    f.ops();
    let p = f.disk("pci0/host0/block", "sda", "1", true, "8:0");
    f.dev_link("8:1", &p);

    let r = provision(&f.sys, &f.cg, (8, 1), "jkbase-build", CAPS);

    assert_eq!(
        r.device.as_deref(),
        Some("8:0"),
        "blk-throttle refuses partitions"
    );
    assert!(f.io_max("jkbase-build").starts_with("8:0 rbps="));
}

#[test]
fn ssd_and_nvme_are_left_alone() {
    let f = Fake::new();
    let p = f.disk("pci0/nvme/nvme0/block", "nvme0n1", "p2", false, "259:0");
    f.dev_link("259:1", &p);

    let r = provision(&f.sys, &f.cg, (259, 1), "jkbase-build", CAPS);

    assert_eq!(r.skipped, ["nvme0n1"]);
    assert!(r.capped.is_empty() && r.cleared.is_empty() && r.failures.is_empty());
    assert_eq!(f.io_max("jkbase-build"), "", "not even written");
    assert!(
        f.cg.join(OPS_CGROUP).is_dir(),
        "the ops cgroup exists either way"
    );
    assert_eq!(
        r.host_parent, None,
        "no cap, so helpers stay plain children"
    );
    assert!(!r.delegated);
    assert!(
        !f.cg.join("jkbase-build/cgroup.subtree_control").exists(),
        "an uncapped parent is not delegated"
    );
}

#[test]
fn caps_of_zero_clear_an_earlier_cap_and_leave_uncapped_cgroups_alone() {
    let f = Fake::new();
    f.prod();
    f.ops();
    // An earlier start capped the build parent; ops is uncapped (empty io.max).
    std::fs::write(
        f.cg.join("jkbase-build/io.max"),
        "9:3 rbps=62914560 wbps=62914560 riops=120 wiops=120\n",
    )
    .unwrap();

    let r = provision(&f.sys, &f.cg, (9, 3), "jkbase-build", Caps::NONE);

    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert_eq!(r.cleared, ["jkbase-build"]);
    assert!(r.capped.is_empty());
    assert_eq!(
        f.io_max("jkbase-build"),
        "9:3 rbps=max wbps=max riops=max wiops=max"
    );
    assert_eq!(f.io_max(OPS_CGROUP), "", "never capped, never written");
    assert_eq!(r.host_parent, None);
}

#[test]
fn one_cap_at_zero_leaves_the_other_in_force() {
    let f = Fake::new();
    f.prod();
    let r = provision(
        &f.sys,
        &f.cg,
        (9, 3),
        "jkbase-build",
        Caps { mibps: 0, iops: 80 },
    );
    assert_eq!(
        f.io_max("jkbase-build"),
        "9:3 rbps=max wbps=max riops=80 wiops=80"
    );
    assert!(r.host_parent.is_some(), "an IOPS cap alone still holds");
}

#[test]
fn a_refused_write_is_reported_and_helpers_stay_plain_children() {
    let f = Fake::new();
    f.prod();
    // A directory where io.max should be: the write fails, as without the io controller.
    std::fs::remove_file(f.cg.join("jkbase-build/io.max")).unwrap();
    std::fs::create_dir(f.cg.join("jkbase-build/io.max")).unwrap();

    let r = provision(&f.sys, &f.cg, (9, 3), "jkbase-build", CAPS);

    assert!(!r.capped.contains(&"jkbase-build".to_string()));
    assert!(
        r.failures.iter().any(|e| e.contains("jkbase-build")),
        "{:?}",
        r.failures
    );
    assert_eq!(r.host_parent, None);
    assert!(!r.delegated);
    assert!(
        !f.cg.join("jkbase-build/cgroup.subtree_control").exists(),
        "a parent whose cap failed is not delegated"
    );
}

#[test]
fn an_unknown_device_or_missing_build_parent_does_nothing() {
    let f = Fake::new();
    assert!(backing_disks(&f.sys, (1, 2)).is_empty());
    assert_eq!(throttle_device(&f.sys, (1, 2)), None);
    std::fs::remove_dir_all(f.cg.join("jkbase-build")).unwrap();
    let r = provision(&f.sys, &f.cg, (1, 2), "jkbase-build", CAPS);
    assert_eq!(r.host_parent, None, "no build cgroup, no host leaves");
    assert_eq!(r.failures.len(), 1, "{:?}", r.failures);
    assert!(
        r.failures[0].contains("not a block device"),
        "btrfs/ZFS/overlay: loud, not silent: {:?}",
        r.failures
    );

    // A rotational host whose build parent is missing caps ops and names no leaf.
    f.prod();
    f.ops();
    let r = provision(&f.sys, &f.cg, (9, 3), "jkbase-build", CAPS);
    assert_eq!(r.capped, [OPS_CGROUP]);
    assert_eq!(r.host_parent, None);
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
fn io_max_lines_are_matched_by_device_and_only_our_shape_parses() {
    let ours = "9:3 rbps=62914560 wbps=62914560 riops=120 wiops=120\n";
    assert_eq!(parse_cap(ours, "9:3"), Some(CAPS));
    assert_eq!(
        parse_cap(ours, "9:31"),
        Some(Caps::NONE),
        "no line: uncapped"
    );
    assert_eq!(parse_cap("", "9:3"), Some(Caps::NONE));
    assert_eq!(
        parse_cap("9:3 rbps=max wbps=max riops=80 wiops=80", "9:3"),
        Some(Caps { mibps: 0, iops: 80 })
    );
    // An operator's asymmetric cap is not ours: None, so it is overwritten, not trusted.
    assert_eq!(
        parse_cap("9:3 rbps=max wbps=1000 riops=max wiops=max", "9:3"),
        None
    );
    assert_eq!(parse_cap("9:3 rbps=junk", "9:3"), None);
}

/// On-box, against the real kernel: `JKB_IO_DATA_DIR=<dir on a rotational disk> <testbin>
/// --ignored onbox_caps`, as root. CHANGES THE HOST: jkbase-build / jkbase-ops get the default
/// caps on that device, as a real server start would. Skips without the variable (so
/// `tools/dev test` leaves the box alone).
#[test]
#[ignore]
fn onbox_caps_builds_and_routes_build_subprocesses() {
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
        CAPS,
    );
    eprintln!("{r:?}");
    assert!(r.failures.is_empty(), "{:?}", r.failures);
    assert!(!r.rotational.is_empty(), "no rotational disk under {dir:?}");
    let majmin = r.device.clone().unwrap();
    for c in ["jkbase-build", OPS_CGROUP] {
        assert_eq!(read_cap(&cg.join(c), &majmin), Some(CAPS), "{c}");
    }
    // Two builds' host subprocesses really run in their OWN leaves, each a direct child of the
    // capped parent (so blk-throttle serves them round-robin), and the leaves go with the builds.
    let parent = r.host_parent.expect("build parent exists");
    let cgroup_of = |io: &jkbase_orch::host_io::BuildIo| {
        let out = io
            .command("cat")
            .unwrap()
            .arg("/proc/self/cgroup")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let a = jkbase_orch::host_io::BuildIo::under(Some(&parent), "b1-s-onbox").unwrap();
    let b = jkbase_orch::host_io::BuildIo::under(Some(&parent), "b2-s-onbox").unwrap();
    let (in_a, in_b) = (cgroup_of(&a), cgroup_of(&b));
    eprintln!("{in_a}\n{in_b}");
    assert_ne!(in_a, in_b);
    for (io, got) in [(&a, &in_a), (&b, &in_b)] {
        let name = io.leaf().unwrap().file_name().unwrap().to_str().unwrap();
        assert_eq!(*got, format!("0::/jkbase-build/{name}"));
    }
    let leaves = [
        a.leaf().unwrap().to_path_buf(),
        b.leaf().unwrap().to_path_buf(),
    ];
    drop((a, b));
    assert!(
        leaves.iter().all(|l| !l.exists()),
        "no cgroup leaks per build"
    );
}
