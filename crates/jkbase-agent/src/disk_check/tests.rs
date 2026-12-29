use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

const NAME: &str = ".jkbase-disk-check";

/// A data disk's root as an app leaves it.
fn disk() -> (tempfile::TempDir, DiskCheck) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("volumes")).unwrap();
    let check = of(dir.path());
    (dir, check)
}

fn of(root: &Path) -> DiskCheck {
    DiskCheck::new(Some(File::open(root)))
}

fn ask(check: &DiskCheck, number: u64) -> DiskAnswer {
    let asked = check.asked(Some(&format!("disk={number}")));
    asked.unwrap().expect("there is a disk")
}

/// Ask as the host does: again until its number is done. A busy machine's disk may take long to sync.
fn done(check: &DiskCheck, number: u64) -> Finished {
    let until = Instant::now() + Duration::from_secs(150);
    loop {
        let answer = ask(check, number);
        match answer.last {
            Some(last) if last.number == number => return last,
            _ => assert!(Instant::now() < until, "{answer:?}"),
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn error(check: &DiskCheck, number: u64) -> String {
    done(check, number).error.expect("an error")
}

/// A disk that ends a write only when told how.
fn stuck() -> (
    DiskCheck,
    mpsc::Sender<Result<(), String>>,
    Arc<AtomicUsize>,
) {
    let (tell, told) = mpsc::channel();
    let (told, begun) = (Mutex::new(told), Arc::new(AtomicUsize::new(0)));
    let count = begun.clone();
    let write = move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        told.lock().unwrap().recv().unwrap()
    };
    (DiskCheck::writing(Some(Arc::new(write))), tell, begun)
}

/// A disk whose writes end at once, and how many there were.
pub(crate) fn counting() -> (DiskCheck, Arc<AtomicUsize>) {
    let begun = Arc::new(AtomicUsize::new(0));
    let count = begun.clone();
    let write = move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    (DiskCheck::writing(Some(Arc::new(write))), begun)
}

#[test]
fn nothing_is_made_before_the_first_question_and_one_block_after_it() {
    let (dir, check) = disk();
    let file = dir.path().join(NAME);
    let listed = || std::fs::read_dir(dir.path()).unwrap().count();
    for query in [None, Some(""), Some("a=1"), Some("disks=1&xdisk=2")] {
        assert_eq!(check.asked(query), Ok(None), "{query:?}");
    }
    assert_eq!(listed(), 1);
    assert_eq!(done(&check, 7).error, None);
    let inode = file.metadata().unwrap().ino();
    for number in [8, 3, u64::MAX, 0] {
        assert_eq!(done(&check, number).error, None);
        let held = std::fs::read(&file).unwrap();
        assert_eq!(held.len(), BLOCK);
        let line = [MARK, format!("{number}\n").as_bytes()].concat();
        assert!(held.starts_with(&line), "{number}");
        assert!(held[line.len()..].iter().all(|b| *b == 0), "{number}");
    }
    let md = file.metadata().unwrap();
    assert_eq!((md.ino(), md.mode() & 0o777, listed()), (inode, 0o600, 2));
    // An agent that boots later finds its own again.
    assert_eq!(done(&of(dir.path()), 9).error, None);
    assert_eq!(file.metadata().unwrap().ino(), inode);
}

#[test]
fn a_vm_without_a_data_disk_says_nothing_of_one() {
    let check = DiskCheck::new(None);
    for query in ["disk=1", "disk=", "disk=x"] {
        assert_eq!(check.asked(Some(query)), Ok(None), "{query}");
    }
}

#[test]
fn a_disk_that_could_not_be_mounted_is_an_error() {
    let failed = io::Error::from_raw_os_error(libc::EUCLEAN);
    let said = error(&DiskCheck::new(Some(Err(failed))), 1);
    assert!(said.starts_with("the data disk isn't mounted: "), "{said}");
}

#[test]
fn only_one_whole_number_is_a_question() {
    for (query, number) in [
        ("disk=0", 0),
        ("disk=007", 7),
        ("disk=18446744073709551615", u64::MAX),
        ("a=b&disk=5&c", 5),
    ] {
        assert_eq!(number_in(query), Ok(Some(number)), "{query}");
    }
    for query in [
        "disk",
        "disk=",
        "disk=+1",
        "disk=-1",
        "disk=1.0",
        "disk=1 ",
        "disk=%31",
        "disk=x",
        "disk=18446744073709551616",
        "disk=1&disk=1",
        "disk=1&disk",
    ] {
        assert_eq!(number_in(query), Err(NotANumber), "{query}");
    }
    let (check, begun) = counting();
    assert_eq!(check.asked(Some("disk=x")), Err(NotANumber));
    assert_eq!(begun.load(Ordering::SeqCst), 0);
}

/// Any number but the last one done is a new question; that one is never written again.
#[test]
fn a_repeated_number_is_answered_from_memory_and_a_lower_one_is_new() {
    let (check, begun) = counting();
    for (writes, number) in [(1, 5), (1, 5), (2, 6), (3, 5), (4, u64::MAX), (5, 1)] {
        let last = done(&check, number);
        assert_eq!((last.number, last.error), (number, None));
        assert_eq!(begun.load(Ordering::SeqCst), writes, "{number}");
        assert_eq!(ask(&check, number).open, None);
    }
}

#[test]
fn a_hung_write_is_told_at_once_and_no_other_begins() {
    let (check, tell, begun) = stuck();
    let first = ask(&check, 1);
    assert_eq!((first.last, first.open.unwrap().number), (None, 1));
    std::thread::sleep(Duration::from_millis(30));
    let asked = Instant::now();
    for number in 0..1000 {
        let open = ask(&check, number).open.unwrap();
        assert_eq!(open.number, 1);
        assert!(open.waited_ms >= 30, "{open:?}");
    }
    assert!(asked.elapsed() < Duration::from_secs(5));
    assert_eq!(begun.load(Ordering::SeqCst), 1);

    tell.send(Ok(())).unwrap();
    let last = done(&check, 1);
    assert!(last.took_ms >= 30 && last.error.is_none(), "{last:?}");

    // The next one hangs too: the last answer stays beside it, and its end is told in its turn.
    let next = ask(&check, 2);
    assert_eq!((next.last, next.open.unwrap().number), (Some(last), 2));
    tell.send(Err("full".into())).unwrap();
    assert_eq!(error(&check, 2), "full");
    assert_eq!(begun.load(Ordering::SeqCst), 2);
}

/// Told in the system's words, and over with a new number once the disk is well.
#[test]
fn an_error_is_an_answer() {
    let full = Arc::new(Mutex::new(Some(libc::ENOSPC)));
    let disk = full.clone();
    let write = move |_| match *disk.lock().unwrap() {
        Some(code) => Err(said("write", io::Error::from_raw_os_error(code))),
        None => Ok(()),
    };
    let check = DiskCheck::writing(Some(Arc::new(write)));
    assert_eq!(
        error(&check, 1),
        "write: No space left on device (os error 28)"
    );
    *full.lock().unwrap() = Some(libc::EROFS);
    assert_eq!(
        error(&check, 2),
        "write: Read-only file system (os error 30)"
    );
    *full.lock().unwrap() = None;
    assert!(done(&check, 2).error.is_some(), "a number has one answer");
    assert_eq!(done(&check, 3).error, None);
}

#[test]
fn an_error_is_cut_between_letters() {
    let long = "ü".repeat(DISK_ERROR_MAX);
    let write = move |_| Err(format!("x{long}"));
    let said = error(&DiskCheck::writing(Some(Arc::new(write))), 1);
    assert_eq!(said.len(), DISK_ERROR_MAX - 1);
}

#[test]
fn a_directory_that_takes_no_file_is_an_error() {
    let (dir, check) = disk();
    let allow = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(dir.path(), mode).unwrap();
    };
    allow(0o555);
    let last = done(&check, 1);
    allow(0o755);
    // SAFETY: takes nothing, touches nothing.
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(
            last.error.unwrap(),
            "create: Permission denied (os error 13)"
        );
    }
    assert_eq!(done(&check, 2).error, None);
}

/// Everything a tenant could put in the file's place, before the first question or between two:
/// an error in fixed words, and the thing itself is as it was.
#[test]
fn whatever_else_has_the_name_is_left_alone() {
    const TAKEN: &str = "the check's file name is taken by something else";
    type Put = fn(&Path, &Path);
    let puts: [(&str, Put); 10] = [
        ("a link to a file", |at, theirs| {
            symlink(theirs, at).unwrap()
        }),
        ("a link to nothing", |at, _| {
            symlink("volumes/new", at).unwrap()
        }),
        ("a hard link", |at, theirs| {
            std::fs::hard_link(theirs, at).unwrap()
        }),
        ("a hard link to the agent's own", |at, theirs| {
            std::fs::write(theirs, MARK).unwrap();
            std::fs::hard_link(theirs, at).unwrap()
        }),
        ("their file, moved", |at, theirs| {
            std::fs::copy(theirs, at).map(drop).unwrap()
        }),
        ("a file as long as the agent's", |at, _| {
            std::fs::write(at, [b'x'; BLOCK]).unwrap()
        }),
        ("a longer one", |at, _| {
            std::fs::write(at, [MARK, &[0; BLOCK]].concat()).unwrap()
        }),
        ("a directory", |at, _| std::fs::create_dir(at).unwrap()),
        ("a FIFO", |at, _| {
            let c = std::ffi::CString::new(at.to_str().unwrap()).unwrap();
            // SAFETY: a live NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        }),
        ("a socket", |at, _| {
            std::os::unix::net::UnixListener::bind(at)
                .map(drop)
                .unwrap()
        }),
    ];
    for (what, put) in puts {
        for swapped in [false, true] {
            let (dir, check) = disk();
            let at = dir.path().join(NAME);
            let theirs = dir.path().join("volumes/theirs");
            std::fs::write(&theirs, "the tenant's own words").unwrap();
            if swapped {
                assert_eq!(done(&check, 1).error, None);
                std::fs::remove_file(&at).unwrap();
            }
            put(&at, &theirs);
            let look = |p: &PathBuf| {
                let md = p.symlink_metadata().unwrap();
                let held = md.is_file().then(|| std::fs::read(p).unwrap());
                (md.ino(), md.len(), md.mode(), md.nlink(), held)
            };
            let before = (look(&at), look(&theirs));
            for number in [2, 3] {
                assert_eq!(error(&check, number), TAKEN, "{what}, swapped: {swapped}");
            }
            assert_eq!((look(&at), look(&theirs)), before, "{what}");
            assert!(!dir.path().join("volumes/new").exists(), "{what}");
            // Out of the way: all is well again.
            let _ = std::fs::remove_file(&at).or_else(|_| std::fs::remove_dir(&at));
            assert_eq!(done(&check, 4).error, None, "{what}");
        }
    }
}

/// Made, and then the disk was full: the next question goes on with it.
#[test]
fn an_empty_file_is_the_agents() {
    let (dir, check) = disk();
    std::fs::write(dir.path().join(NAME), "").unwrap();
    assert_eq!(done(&check, 1).error, None);
}

/// The disk is held by its root: another directory in its place isn't asked instead.
#[test]
fn the_root_is_not_looked_up_again() {
    let (dir, check) = disk();
    let (root, moved) = (dir.path().join("root"), dir.path().join("moved"));
    drop(check);
    std::fs::create_dir(&root).unwrap();
    let check = of(&root);
    std::fs::rename(&root, &moved).unwrap();
    std::fs::create_dir(&root).unwrap();
    assert_eq!(done(&check, 1).error, None);
    assert!(moved.join(NAME).exists() && !root.join(NAME).exists());
}

/// A tenant may hold a lease on the file, which an open that blocks would sit out.
#[test]
fn a_lease_on_the_file_does_not_hold_the_check() {
    let (dir, check) = disk();
    assert_eq!(done(&check, 1).error, None);
    let theirs = File::open(dir.path().join(NAME)).unwrap();
    let lease = |kind: libc::c_int| {
        // SAFETY: a live fd; the signal of a broken lease would end the test.
        unsafe {
            libc::signal(libc::SIGIO, libc::SIG_IGN);
            libc::fcntl(theirs.as_raw_fd(), libc::F_SETLEASE, kind)
        }
    };
    assert_eq!(lease(libc::F_RDLCK), 0, "{}", io::Error::last_os_error());
    let said = error(&check, 2);
    assert!(
        said.starts_with("open: Resource temporarily unavailable"),
        "{said}"
    );
    drop(theirs);
    assert_eq!(done(&check, 3).error, None);
}
