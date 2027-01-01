use super::*;

const MIB: u64 = 1 << 20;

fn staged(mem: &[(u64, u8)], len: u64) -> Staged {
    let s = Staged::empty(Room(0)).unwrap();
    s.state.write_all_at(b"state", 0).unwrap();
    s.mem.set_len(len).unwrap();
    for (at, byte) in mem {
        s.mem.write_all_at(&[*byte], *at).unwrap();
    }
    s
}

/// Byte for byte the guest's memory, but only what it used takes up the disk.
#[test]
fn a_copy_is_whole_and_leaves_out_the_empty_memory() {
    let dir = tempfile::tempdir().unwrap();
    // The first byte, both sides of a piece's end, and a last piece that isn't a full one.
    let len = 300 * MIB + 4096;
    let edge = PIECE as u64;
    let used = [
        (0, 1),
        (edge - 1, 2),
        (edge, 3),
        (70 * MIB, 4),
        (len - 1, 5),
    ];
    staged(&used, len)
        .copy_to(dir.path(), &AtomicBool::new(false))
        .unwrap();

    let (state, mem) = files_in(dir.path());
    assert_eq!(std::fs::read(state).unwrap(), b"state");
    let got = std::fs::read(&mem).unwrap();
    assert_eq!(got.len() as u64, len);
    let set: Vec<(u64, u8)> = (0..).zip(got).filter(|(_, b)| *b != 0).collect();
    assert_eq!(set, used);
    assert!(std::fs::metadata(&mem).unwrap().blocks() * 512 <= MIB);
}

#[test]
fn a_stopped_copy_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let r = staged(&[], MIB).copy_to(dir.path(), &AtomicBool::new(true));
    assert!(format!("{:#}", r.unwrap_err()).contains("stopped"));
}

/// Firecracker opens the RAM file by a path, as a process of its own.
#[test]
fn another_process_can_write_a_staged_file() {
    let s = Staged::empty(Room(0)).unwrap();
    let done = std::process::Command::new("sh")
        .args(["-c", "printf abc > \"$0\"", &seen_from_outside(&s.mem)])
        .status()
        .unwrap();
    assert!(done.success());
    let mut got = [0; 3];
    s.mem.read_exact_at(&mut got, 0).unwrap();
    assert_eq!(&got, b"abc");
}

#[test]
fn snapshots_share_the_ram_that_is_free() {
    assert_eq!(Room::needed(128), (128 << 20) + BESIDES_GUEST);
    let promised = AtomicU64::new(0);
    let free = RAM_KEPT + 5 * MIB;
    let first = Room::within(3 * MIB, free, &promised);
    assert!(first.is_some());
    assert!(Room::within(3 * MIB, free, &promised).is_none());
    assert_eq!(
        promised.load(Ordering::SeqCst),
        3 * MIB,
        "a refusal keeps nothing"
    );
    assert!(Room::within(2 * MIB, free, &promised).is_some());
    // They would give back to the real counter.
    std::mem::forget(first);
    assert_eq!(
        available("MemFree: 1 kB\nMemAvailable:   2048 kB\n"),
        Some(2 * MIB)
    );
}

#[test]
fn guest_memory_is_the_large_writable_mappings() {
    let maps = "\
7f0000000000-7f00c0000000 rw-p 00000000 00:00 0 \n\
7f00c0000000-7f00c0001000 ---p 00000000 00:00 0 \n\
7f0100000000-7f0100100000 rw-p 00000000 00:00 0 [heap]\n\
7f0200000000-7f0240000000 r--p 00000000 fd:00 7 /big\n\
7f0300000000-7f0340000000 rw-p 00000000 fd:00 9 /snapshots/mem (deleted)\n";
    let got = large_mappings(maps, 64 * MIB);
    assert_eq!(
        got,
        [
            (0x7f00_0000_0000, 0x7f00_c000_0000),
            (0x7f03_0000_0000, 0x7f03_4000_0000)
        ]
    );
}

/// On a process that waits with a buffer as large as a guest. Not on ourselves: what other tests map and
/// give back meanwhile can't be read.
#[test]
fn a_running_process_is_read_and_a_gone_one_refused() {
    let mut guest = std::process::Command::new("dd")
        .args(["bs=80M", "count=1"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = guest.id();
    let began = std::time::Instant::now();
    let maps = || std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    while large_mappings(&maps(), MemoryReader::GUEST_MAPPING).is_empty() {
        assert!(began.elapsed() < Duration::from_secs(20), "no buffer");
        std::thread::sleep(Duration::from_millis(5));
    }
    let starttime = proc_starttime(pid).unwrap();
    let go = AtomicBool::new(false);
    MemoryReader { pid, starttime }.read_in(&go).unwrap();
    let reused = MemoryReader {
        pid,
        starttime: starttime + 1,
    };
    assert!(reused.read_in(&go).is_err());
    let stop = AtomicBool::new(true);
    assert!(MemoryReader { pid, starttime }.read_in(&stop).is_err());
    guest.kill().unwrap();
    guest.wait().unwrap();
    assert!(MemoryReader { pid, starttime }.read_in(&go).is_err());
}

/// A busy disk makes a snapshot slow, which is no reason to give the VM up; one that hangs is.
#[tokio::test(start_paused = true)]
async fn only_a_snapshot_that_stands_still_is_given_up() {
    let quiet = Duration::from_secs(60);
    let began = Instant::now();
    let slow = async {
        tokio::time::sleep(Duration::from_secs(1000)).await;
        Ok(())
    };
    while_it_moves(slow, || began.elapsed().as_secs() / 30, quiet, None)
        .await
        .unwrap();

    let began = Instant::now();
    let hung = std::future::pending();
    assert!(while_it_moves(hung, || 7, quiet, None).await.is_err());
    assert!(began.elapsed() < Duration::from_secs(70));
}

/// A VMM that cuts its file and lets it grow again, over and over, doesn't keep its room by that.
#[tokio::test(start_paused = true)]
async fn a_snapshot_into_ram_ends_however_busy_it_looks() {
    let began = Instant::now();
    let busy = || began.elapsed().as_secs() % 2;
    let never = std::future::pending();
    let e = while_it_moves(never, busy, QUIET, Some(INTO_RAM)).await;
    assert!(e.unwrap_err().is::<Hung>());
    assert!(began.elapsed() < INTO_RAM + Duration::from_secs(2));
    // Drives as slow to flush as they may be, and then the memory.
    let slow = async {
        tokio::time::sleep(QUIET + Duration::from_secs(200)).await;
        Ok(())
    };
    let began = Instant::now();
    let written = || began.elapsed().saturating_sub(QUIET / 2).as_secs();
    while_it_moves(slow, written, QUIET, Some(INTO_RAM))
        .await
        .unwrap();
}

/// As sysfs has it: what is under a device is a link to that one's directory.
#[test]
fn a_loops_file_is_found_from_the_device_over_it_too() {
    let sys = tempfile::tempdir().unwrap();
    let (at, slaves) = (sys.path(), sys.path().join("dm-3/slaves"));
    std::fs::create_dir_all(at.join("loop7/loop")).unwrap();
    std::fs::write(at.join("loop7/loop/backing_file"), "/disks/a b.img\n").unwrap();
    std::fs::create_dir_all(&slaves).unwrap();
    assert!(file_under(at, "dm-3").is_err());
    std::os::unix::fs::symlink(at.join("loop7"), slaves.join("loop7")).unwrap();
    for name in ["loop7", "dm-3"] {
        assert_eq!(file_under(at, name).unwrap(), Path::new("/disks/a b.img"));
    }
}

#[test]
fn a_drive_is_known_by_its_device() {
    assert_eq!(loop_number(true, libc::makedev(7, 300)), Some(300));
    assert_eq!(loop_number(true, libc::makedev(8, 0)), None);
    assert_eq!(loop_number(false, libc::makedev(7, 3)), None);
}

/// A copy's live device, whose major number is only known from sysfs. Any other device is no drive.
#[test]
fn a_drive_over_a_loop_is_known_by_its_device_too() {
    let sys = tempfile::tempdir().unwrap();
    let block = sys.path().join("dev/block");
    std::fs::create_dir_all(&block).unwrap();
    for (n, dev) in [("252:3", "dm-3"), ("8:0", "sda")] {
        let at = Path::new("../../devices/virtual/block").join(dev);
        std::os::unix::fs::symlink(at, block.join(n)).unwrap();
    }
    let name =
        |is_block, major, minor| drive_name(sys.path(), is_block, libc::makedev(major, minor));
    assert_eq!(name(true, 252, 3).as_deref(), Some("dm-3"));
    assert_eq!(name(true, 7, 300).as_deref(), Some("loop300"));
    assert_eq!(name(true, 8, 0), None);
    assert_eq!(name(true, 252, 4), None);
    assert_eq!(name(false, 252, 3), None);
}

/// Firecracker can write whatever it likes there until it is dead.
#[test]
fn what_firecracker_left_on_the_disk_has_to_be_as_long_as_a_whole_snapshot() {
    for (state, mem, ok) in [
        (1, 2 * MIB, true),
        (BESIDES_GUEST, 2 * MIB, true),
        (0, 2 * MIB, false),
        (BESIDES_GUEST + 1, 2 * MIB, false),
        (1, 0, false),
        (1, 2 * MIB - 1, false),
        (1, 2 * MIB + 1, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (state_path, mem_path) = files_in(dir.path());
        for (path, len) in [(&state_path, state), (&mem_path, mem)] {
            File::create(path).unwrap().set_len(len).unwrap();
        }
        let checked = ByFirecracker(dir.path().into()).check(2);
        assert_eq!(checked.is_ok(), ok, "{state} {mem}: {checked:?}");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::rename(&mem_path, &elsewhere).unwrap();
        assert!(ByFirecracker(dir.path().into()).check(2).is_err());
        std::os::unix::fs::symlink(&elsewhere, &mem_path).unwrap();
        assert!(ByFirecracker(dir.path().into()).check(2).is_err());
    }
}
