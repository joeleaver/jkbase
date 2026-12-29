//! Step 8: the runbook's look before a disk is saved (docs/restore-control.md, "Look first") says stop, and
//! `restore-disk --replace` refuses and changes nothing.
//!
//! **The state:** the server was killed while it copied the disk, so the VM runs on the copy's device, over the
//! loop device; then the disk's file was deleted. Of all states that are a stop this one would hurt most if it
//! passed for sound: only the loop device names the disk, and reading that needn't show what the VM wrote through
//! the device above it. A file saved from it can lack the newest mail and still compare as the same, and the restart
//! that comes next destroys the only place that has it.

use super::client::{Mail, User};
use super::replace::{BLOG, disk_of};
use super::world::{self, output};
use super::{LONG, SOURCE, Server, vmm_of};
use jkbase_control::store::Store;
use jkbase_substrate::disk_copy::Place;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const VM: &str = "blog.mail";
const LOOPS: &str = "losetup --list --noheadings --output NAME,AUTOCLEAR,BACK-FILE";

fn runbook() -> String {
    let book = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/restore-control.md");
    std::fs::read_to_string(book).unwrap()
}

/// Run `line` of the runbook, with what its placeholders stand for; returns what it printed, without errors and warnings.
fn typed(line: &str, means: &[(&str, &str)]) -> String {
    assert!(runbook().contains(line), "not in the runbook: {line}");
    let line = means
        .iter()
        .fold(line.to_string(), |l, (a, b)| l.replace(a, b));
    let out = Command::new("bash").args(["-c", &line]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let errors = String::from_utf8_lossy(&out.stderr);
    println!("[runbook] {line}\n{said}{errors}");
    said
}

/// The runbook's look at the disk of `project`'s mail server on the device `dev`: why to stop, if anything.
pub(super) fn look(project: &str, dev: &str) -> Vec<String> {
    let mut why = Vec::new();
    let n = dev.strip_prefix("/dev/loop").unwrap();
    // The runbook names the file, and leaves it to the reader how to read it.
    let leaf = "/sys/fs/cgroup/jkbase-mail/<id>/cgroup.procs";
    assert!(runbook().contains(leaf));
    let leaf = leaf.replace("<id>", project);
    let pids = std::fs::read_to_string(leaf).unwrap_or_default();
    let pids: Vec<_> = pids.lines().collect();
    if pids.len() != 1 {
        why.push(format!("not one process: {pids:?}"));
    }
    for pid in pids {
        let open = typed("sudo ls -lL /proc/<pid>/fd | grep '^b'", &[("<pid>", pid)]);
        let words = open.split_whitespace();
        let mut pairs = words.clone().zip(words.skip(1));
        if !pairs.any(|(a, b)| a == "7," && b == n) {
            why.push(format!("process {pid} doesn't have 7, {n} open"));
        }
    }
    // Else its silence would be an error's.
    assert!(Path::new(&format!("/sys/block/loop{n}/holders")).is_dir());
    let above = typed("ls /sys/block/loop<n>/holders", &[("<n>", n)]);
    if !above.is_empty() {
        why.push(format!("on top of the device: {}", above.trim()));
    }
    why
}

/// All that the command could have changed.
fn all_of_it(data: &Path) -> Vec<String> {
    fn walk(dir: &Path, all: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let m = e.path().symlink_metadata().unwrap();
            all.push(format!("{} {} {}", e.path().display(), m.ino(), m.len()));
            if m.is_dir() {
                walk(&e.path(), all);
            }
        }
    }
    let mut all = vec![format!("VM {:?}", vmm_of(BLOG))];
    for dir in ["disk-restore", "mail/data-disks", "mail/disk-areas"] {
        walk(&data.join(dir), &mut all);
    }
    let its = |command: &str, of: &str| {
        let (ok, said) = output(command);
        assert!(ok, "{command}: {said}");
        let lines = said.lines().filter(|l| l.contains(of));
        lines.map(String::from).collect::<Vec<_>>()
    };
    all.extend(its(LOOPS, data.to_str().unwrap()));
    all.extend(its("dmsetup table", VM));
    let store = Store::open(&data.join("jkbase.redb")).unwrap();
    all.push(format!("{:?}", store.mailbox_plane(BLOG).unwrap()));
    all.sort();
    all
}

/// The number of the device-mapper device `name`, and how many have it open. `None`: there is none.
fn device(name: &str) -> Option<(u64, u32)> {
    let ask = "dmsetup info -c --noheadings --separator : -o major,minor,open";
    let (ok, said) = output(&format!("{ask} {name}"));
    let mut of = said.trim().split(':').map(|n| n.parse::<u32>().ok());
    let (major, minor, open) = (of.next()??, of.next()??, of.next()??);
    ok.then(|| (libc::makedev(major, minor), open))
}

fn has_open(pid: u32, rdev: u64) -> bool {
    let open = std::fs::read_dir(format!("/proc/{pid}/fd"));
    let mut open = open.into_iter().flatten().flatten();
    open.any(|fd| std::fs::metadata(fd.path()).is_ok_and(|m| m.rdev() == rdev))
}

/// The server dies while it reads the frozen disk, with the VM on the live device.
fn cut_short(data: &Path) {
    let place = Place::new(data.join("mail/disk-areas"));
    let (live, frozen) = (place.live(VM), place.frozen(VM));
    let mut server = Server::start(SOURCE);
    server.does(&format!("backup a day later {BLOG}"));
    drop(server);
    let server = Server::start(SOURCE);
    let begun = Instant::now();
    let copies = || {
        let vm_is_there = device(&live)
            .zip(vmm_of(BLOG))
            .is_some_and(|((rdev, _), pid)| has_open(pid, rdev));
        let id = server.child.id();
        vm_is_there && device(&frozen).is_some_and(|(rdev, _)| has_open(id, rdev))
    };
    while !copies() {
        assert!(begun.elapsed() < LONG, "no copy begins");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(server);
    assert!(device(&live).is_some() && device(&frozen).is_some());
}

pub(super) fn a_copy_was_cut_short(data: &Path, bo: &User, refused: &dyn Fn(&[&str]) -> String) {
    let disk = disk_of(data, BLOG);
    cut_short(data);
    let ip = {
        let store = Store::open(&data.join("jkbase.redb")).unwrap();
        store.get_vm_allocation(VM).unwrap().unwrap().ip
    };
    let image = jkbase_common::vm_paths::metadata_image(data, VM);
    let facts = crate::layer_plan::mail_facts_of(&image).unwrap().unwrap();
    let mail = Mail::new(&ip, &facts.admin_secret);
    // Written through the device on top, with no server there.
    mail.append(bo, 1, 1 << 10).unwrap();
    let had = mail.count(bo);
    let replace = ["--project", BLOG, "--newest", "--replace", "--yes"];
    let on = world::loops_on(&disk);
    assert_eq!(on.len(), 1, "{on:?}");

    // The file is still there: refused for the copy's sake.
    let before = all_of_it(data);
    let no = refused(&replace);
    for what in [
        "a backup of it was cut short",
        "Nothing was stopped",
        "No mail disk was placed",
        &on[0],
    ] {
        assert!(no.contains(what), "{what:?} isn't said");
    }
    assert_eq!(all_of_it(data), before, "the command changed something");
    let left = typed(
        r"sudo dmsetup ls | grep -E ':<id>(\.mail)?[[:space:]]'",
        &[("<id>", BLOG)],
    );
    assert_eq!(left.lines().count(), 2, "{left}");

    // The file is deleted. The runbook has these three looked at, and says stop.
    std::fs::remove_file(&disk).unwrap();
    let before = all_of_it(data);
    let deleted = typed(r"sudo losetup -a | grep '\.img.*(deleted)'", &[]);
    let its: Vec<_> = deleted
        .lines()
        .filter(|l| l.contains("/blog.mail.img"))
        .collect();
    assert_eq!(its.len(), 1, "{deleted}");
    assert!(its[0].starts_with(&format!("{}:", on[0])), "{deleted}");
    let why = look(BLOG, &on[0]);
    println!("the look says STOP: {why:?}");
    assert_eq!(why.len(), 2, "{why:?}");
    assert!(why[0].contains("doesn't have 7, ") && why[1].contains("on top"));
    let no = refused(&replace);
    for what in [
        "there is none under its name any more",
        "copy the device to a file first",
        "No mail disk was placed",
        &on[0],
    ] {
        assert!(no.contains(what), "{what:?} isn't said");
    }
    assert_eq!(all_of_it(data), before, "the command changed something");
    assert_eq!(
        mail.count(bo),
        had,
        "its mail server runs on, with all it had"
    );
}

/// The run's own clean-up took the devices of the copy too. The kernel may let go of them a little later.
pub(super) fn nothing_left(data: &Path) {
    let begun = Instant::now();
    loop {
        let (ok, devices) = output("dmsetup ls");
        let loops = world::loops_on(data);
        if ok && !devices.contains(VM) && loops.is_empty() {
            return;
        }
        assert!(begun.elapsed() < LONG, "left: {devices} {loops:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}
