use super::*;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Ordinary files in `dir` that stand for those on the tmpfs.
pub(in crate::vm::jailed) fn files_in(dir: &Path, size: u64) -> RamFiles {
    let open = |name| {
        let all = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(name));
        all.unwrap()
    };
    RamFiles {
        state: open(STATE),
        mem: open(MEM),
        size,
        kept: None,
    }
}

const LIMITS: [(&str, u64); 2] = [("memory.max", 1000), ("memory.swap.max", 20)];

fn leaf(dir: &Path) {
    for (name, _) in LIMITS {
        File::create(dir.join(name)).unwrap();
    }
}

fn raise(files: &Arc<Mutex<RamFiles>>, dir: &Path) -> Result<Raised> {
    let files = files.clone().try_lock_owned().unwrap();
    Raised::new(files, dir, LIMITS, Room::unchecked())
}

/// What was written to a limit, one after the other: a cgroup takes only the last.
fn said(dir: &Path) -> [String; 2] {
    LIMITS.map(|(name, _)| std::fs::read_to_string(dir.join(name)).unwrap())
}

#[test]
fn a_snapshot_has_its_room_until_it_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    leaf(dir.path());
    let files = Arc::new(Mutex::new(files_in(dir.path(), 500)));
    std::fs::write(dir.path().join(MEM), "the VMM's, from before").unwrap();
    let raised = raise(&files, dir.path()).unwrap();
    assert_eq!(said(dir.path()), ["1500\n", "520\n"]);
    let len = |name| std::fs::metadata(dir.path().join(name)).unwrap().len();
    assert_eq!(len(MEM), 0, "emptied before");
    assert!(files.try_lock().is_err(), "one at a time");
    for name in [STATE, MEM] {
        std::fs::write(dir.path().join(name), "a snapshot").unwrap();
    }
    raised.end();
    assert_eq!((len(STATE), len(MEM)), (0, 0));
    assert_eq!(said(dir.path()), ["1500\n1000\n", "520\n20\n"]);
    assert!(files.try_lock().is_ok());
}

/// Dropped on a runtime's thread it gives back all the same, a little later.
#[tokio::test]
async fn a_dropped_one_gives_back_too() {
    let dir = tempfile::tempdir().unwrap();
    leaf(dir.path());
    let files = Arc::new(Mutex::new(files_in(dir.path(), 500)));
    let raised = raise(&files, dir.path()).unwrap();
    std::fs::write(dir.path().join(MEM), "half").unwrap();
    drop(raised);
    let files = files.lock().await;
    assert_eq!(files.mem.metadata().unwrap().len(), 0);
    assert_eq!(said(dir.path()), ["1500\n1000\n", "520\n20\n"]);
}

/// P0-JAIL-RAM-2, and by it the order: lowered over a full file the VM would be killed.
#[test]
fn limits_stay_raised_over_files_that_cant_be_emptied() {
    let dir = tempfile::tempdir().unwrap();
    leaf(dir.path());
    drop(files_in(dir.path(), 500));
    let read_only = |name| File::open(dir.path().join(name)).unwrap();
    let files = Arc::new(Mutex::new(RamFiles {
        state: read_only(STATE),
        mem: read_only(MEM),
        size: 500,
        kept: None,
    }));
    let open = |name| File::options().write(true).open(dir.path().join(name));
    drop(Held {
        limits: LIMITS.map(|(name, normal)| (open(name).unwrap(), normal)),
        room: Some(Room::unchecked()),
        files: files.clone().try_lock_owned().unwrap(),
    });
    assert_eq!(said(dir.path()), ["", ""]);
    let kept = || files.try_lock().unwrap().kept.is_some();
    assert!(kept(), "the RAM is still used");
    assert!(raise(&files, dir.path()).is_err(), "nor raised again");
    assert!(kept());
    assert_eq!(said(dir.path()), ["", ""]);
    // Once it can be emptied, the next one's end gives both back.
    let writable = files_in(dir.path(), 500);
    let mut there = files.try_lock().unwrap();
    (there.state, there.mem) = (writable.state, writable.mem);
    drop(there);
    raise(&files, dir.path()).unwrap().end();
    assert!(!kept());
}

#[test]
fn a_raise_that_fails_halfway_is_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    File::create(dir.path().join("memory.max")).unwrap();
    let files = Arc::new(Mutex::new(files_in(dir.path(), 500)));
    let max = || std::fs::read_to_string(dir.path().join("memory.max")).unwrap();
    assert!(raise(&files, dir.path()).is_err(), "no such limit");
    assert_eq!(max(), "", "neither is touched");
    // Every write to it fails.
    std::os::unix::fs::symlink("/dev/full", dir.path().join("memory.swap.max")).unwrap();
    assert!(raise(&files, dir.path()).is_err());
    assert_eq!(max(), "1500\n1000\n");
    let files = files.try_lock().unwrap();
    assert!(files.kept.is_some(), "the other one may be raised");
}

#[test]
fn what_isnt_a_mounted_tmpfs_is_no_ram() {
    let dir = tempfile::tempdir().unwrap();
    assert!(RamFiles::find(&dir.path().join("none")).unwrap().is_none());
    assert!(RamFiles::find(dir.path()).unwrap().is_none());
    let ram = dir.path().join("snap/ram");
    std::fs::create_dir_all(&ram).unwrap();
    drop(files_in(&ram, 0));
    // Perhaps on a tmpfs, but on that of all the rest.
    assert!(RamFiles::find(dir.path()).unwrap().is_none());
    std::fs::remove_dir_all(&ram).unwrap();
    std::os::unix::fs::symlink("/dev/shm", &ram).unwrap();
    assert!(RamFiles::find(dir.path()).unwrap().is_none(), "a link");
}

#[test]
#[ignore = "needs root: mounts a tmpfs"]
fn a_vmm_can_fill_its_files_and_make_none() {
    const VMM: u32 = 210_002;
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o755)).unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("snap")).unwrap();
    let files = RamFiles::make(&root, VMM, 1).unwrap();
    assert_eq!(files.size, (1 << 20) + BESIDES_GUEST);
    let ram = root.join("snap/ram");
    let sh = |script: &str| {
        let id = VMM.to_string();
        let out = std::process::Command::new("setpriv")
            .args(["--reuid", &id, "--regid", &id, "--clear-groups"])
            .args(["sh", "-c", script])
            .current_dir(&ram)
            .output();
        out.unwrap().status.success()
    };
    assert!(sh("echo memory > mem && echo state > state"));
    assert_eq!(files.mem.metadata().unwrap().len(), 7);
    for refused in [
        "echo x > other",
        "rm mem",
        "mv mem state",
        "ln mem other",
        "chmod 666 mem",
        // More than it may have.
        "head -c 70M /dev/zero > mem",
    ] {
        assert!(!sh(refused), "{refused}");
    }
    files.truncate().unwrap();
    let left = RamFiles::find(&root).unwrap().expect("found again");
    empty_leftovers(Some(&left)).unwrap();
    // With files still open, as by a copy to the disk.
    super::super::clear::clear(dir.path()).unwrap();
    assert!(!dir.path().exists());
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(!mounts.contains(dir.path().to_str().unwrap()));
}
