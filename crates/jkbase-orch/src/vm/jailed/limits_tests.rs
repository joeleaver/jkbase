use super::super::ram::RamFiles;
use super::super::ram::tests::files_in;
use super::super::tests::{config, jail};
use super::super::*;

/// The jail of a VM that a server left in the middle of a snapshot.
fn left_raised(dir: &Path) -> Jail {
    let jail = jail(&JailConfig {
        cgroup_mount: dir.join("cg"),
        swap_max_bytes: 4096,
        ram_snapshots: true,
        ..config()
    })
    .unwrap();
    std::fs::create_dir_all(&jail.layout.cgroup_dir).unwrap();
    for (file, _) in jail.limits() {
        std::fs::write(jail.layout.cgroup_dir.join(file), "999999999999\n").unwrap();
    }
    std::fs::write(dir.join("mem"), [1; 8192]).unwrap();
    std::fs::write(dir.join("state"), [1; 10]).unwrap();
    jail
}

#[test]
fn an_adopted_vm_is_under_this_servers_limits_and_its_ram_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let mut jail = left_raised(dir.path());
    assert!(jail.verify_limits().is_err());
    let files = files_in(dir.path(), 1 << 20);
    jail.settle_with(Some(files)).unwrap();
    jail.verify_limits().unwrap();
    let swap = std::fs::read_to_string(jail.layout.cgroup_dir.join("memory.swap.max"));
    assert_eq!(swap.unwrap(), "4096");
    for name in ["mem", "state"] {
        assert_eq!(std::fs::metadata(dir.path().join(name)).unwrap().len(), 0);
    }
    assert!(jail.ram_is_free());
    // One without a tmpfs is adopted too, and sleeps by way of the disk.
    jail.settle_with(None).unwrap();
    assert!(!jail.ram_is_free());
    // So is one whose role has none any more.
    jail.config.ram_snapshots = false;
    jail.settle_with(Some(files_in(dir.path(), 1))).unwrap();
    assert!(!jail.ram_is_free());
}

/// P0-JAIL-RAM-2: the kernel would kill the VM.
#[test]
fn limits_are_not_lowered_over_leftovers() {
    let dir = tempfile::tempdir().unwrap();
    let mut jail = left_raised(dir.path());
    let read_only = |name| std::fs::File::open(dir.path().join(name)).unwrap();
    let files = RamFiles {
        state: read_only("state"),
        mem: read_only("mem"),
        size: 1 << 20,
        kept: None,
    };
    assert!(jail.settle_with(Some(files)).is_err());
    let max = std::fs::read_to_string(jail.layout.cgroup_dir.join("memory.max"));
    assert_eq!(max.unwrap(), "999999999999\n");
}

/// P0-JAIL-3 at an adoption: written isn't enough.
#[test]
fn a_limit_that_doesnt_hold_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut jail = left_raised(dir.path());
    let pids = jail.layout.cgroup_dir.join("pids.max");
    std::fs::remove_file(&pids).unwrap();
    std::os::unix::fs::symlink("/dev/null", &pids).unwrap();
    let e = jail.settle_with(None).unwrap_err();
    assert!(format!("{e:#}").contains("pids.max"), "{e:#}");
}

/// Who it is comes before anything is written: here it runs as us, not as the jail's uid.
#[test]
fn a_process_that_isnt_the_vms_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let jail = left_raised(dir.path());
    let me = std::process::id();
    let started = crate::fc_process::proc_starttime(me).unwrap();
    let fc = Path::new("/bin/firecracker");
    let adopted = VmInstance::adopt_jailed("x", fc, &jail.config, dir.path(), me, started);
    assert!(adopted.is_err());
    assert!(jail.verify_limits().is_err(), "they are as they were");
    assert_eq!(
        std::fs::metadata(dir.path().join("mem")).unwrap().len(),
        8192
    );
}
