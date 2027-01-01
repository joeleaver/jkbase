//! Step 7: a mail disk whose content is ruined while its file stays, replaced by `restore-disk --mail --replace`
//! while its VM still runs, with no restart of the machine. Another project's mail VM runs on beside it.
//!
//! **How it is ruined:** every byte of the image is written over from the host, through the file. That needs no
//! mount and reads nothing of the tenant's file system, and the VM keeps its disk and its loop device.

use super::client::User;
use super::hold::{nothing_out, told_at_the_ports};
use super::world::{self, World};
use super::{LEAF, LONG, Pass, stop, vmm, vmm_of};
use serde_json::json;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(super) const BLOG: &str = "blog";
const BO: &str = "bo@blog.example";
const RUIN: u8 = 0xA5;

pub(super) fn disk_of(data: &Path, project: &str) -> PathBuf {
    data.join(format!("mail/data-disks/{project}.mail.img"))
}

fn arrived(p: &Pass, user: &User) -> Vec<String> {
    let found = ["INBOX", "\"Junk Mail\""].map(|folder| p.subjects(user, folder));
    let mut found = found.concat();
    found.sort();
    found
}

/// In step 1: its mailbox, with two letters.
pub(super) fn mail_in(pass: &mut Pass) -> User {
    pass.settles(BLOG, "its first boot");
    pass.server.does(&format!("mailbox {BO}"));
    pass.until("its mailbox", LONG, |p| {
        p.server.ask(&format!("row {BO}"))["there"] == true
    });
    pass.settles(BLOG, "its mailbox");
    let bo = pass.way_in(BO);
    pass.until("its mailbox opens", LONG, |p| p.signs_in(&bo).is_ok());
    for letter in ["b-1", "b-2"] {
        assert_eq!(pass.server.ask(&format!("edge {letter} {BO}")), 250);
    }
    pass.until("its letters", LONG, |p| arrived(p, &bo) == ["b-1", "b-2"]);
    bo
}

fn ruin(disk: &Path) {
    let size = disk.metadata().unwrap().len();
    let mut file = std::fs::File::options().write(true).open(disk).unwrap();
    let junk = vec![RUIN; 1 << 20];
    let mut left = size;
    while left > 0 {
        let n = left.min(junk.len() as u64) as usize;
        file.write_all(&junk[..n]).unwrap();
        left -= n as u64;
    }
    file.sync_all().unwrap();
}

/// How many of `image`'s blocks are the ruin throughout, in percent: its VM wrote some more before its end.
fn ruined(image: &Path) -> u64 {
    const BLOCK: usize = 4096;
    let mut file = std::fs::File::open(image).unwrap();
    let (mut some, mut is, mut all) = (vec![0; 256 * BLOCK], 0, 0);
    loop {
        let n = file.read(&mut some).unwrap();
        if n == 0 {
            return is * 100 / all;
        }
        for block in some[..n].chunks(BLOCK) {
            is += u64::from(block == &[RUIN; BLOCK][..block.len()]);
            all += 1;
        }
    }
}

/// Until `over`: whether the VM `pid` of the project was ever gone with no whole copy there to take its disk's
/// place. A copy gets its name in staging once it is fetched and checked, and changes that for the disk's in one
/// step: with neither, there is none.
fn ended_early(data: &Path, pid: u32, over: Arc<AtomicBool>) -> std::thread::JoinHandle<bool> {
    let fetched = data.join("disk-restore/.restore/disk.img");
    let disk = disk_of(data, BLOG);
    let inode = |of: &Path| of.metadata().unwrap().ino();
    let was = inode(&disk);
    assert!(!fetched.exists(), "a copy from before");
    std::thread::spawn(move || {
        let mut early = false;
        while !over.load(Ordering::Relaxed) {
            // In this order: the VM, the first name, the second.
            early |= vmm_of(BLOG) != Some(pid) && !fetched.exists() && inode(&disk) == was;
            std::thread::sleep(Duration::from_millis(5));
        }
        early
    })
}

pub(super) fn under_its_vm<'a>(
    mut pass: Pass<'a>,
    machine: &World,
    jo: &User,
    bo: &User,
    restore: &dyn Fn(&[&str]) -> String,
) -> Pass<'a> {
    let data = pass.data;
    let [disk, shops] = [BLOG, "shop"].map(|p| disk_of(data, p));
    let known = pass.backup_of(BLOG);
    assert_eq!(
        known["last_checked"]["copy"], known["last_copy"],
        "the newest copy isn't the one that was checked"
    );
    assert_eq!(pass.server.ask(&format!("edge b-late {BO}")), 250);
    pass.until("a letter after the copy", LONG, |p| {
        arrived(p, bo) == ["b-1", "b-2", "b-late"]
    });
    pass.settles(BLOG, "before its ruin");
    let ip = pass.server.ask("address blog");
    let ip = ip.as_str().unwrap();
    let (its, neighbour) = (vmm_of(BLOG).unwrap(), vmm().unwrap());
    let (on, shops_on) = (world::loops_on(&disk), world::loops_on(&shops));
    assert_eq!((on.len(), shops_on.len()), (1, 1), "{on:?} {shops_on:?}");
    // So that its "stop" in step 8 says something.
    let why = stop::look(BLOG, &on[0]);
    assert!(why.is_empty(), "the look says stop of a sound one: {why:?}");

    let was = disk.metadata().unwrap().ino();
    // The runbook stops a unit, which there is none of here: the server is killed, which leaves the VMs as well.
    // Before the ruin, so that neither the VMs' keeper nor the copy job meets that.
    drop(pass);
    assert_eq!(vmm_of(BLOG), Some(its), "its VM went with the server");
    ruin(&disk);
    assert_eq!(vmm_of(BLOG), Some(its), "its VM went before the command");
    assert_eq!(world::loops_on(&disk), on);
    assert!(ruined(&disk) >= 90);
    assert!(restore(&["--project", BLOG]).contains("checked good"));

    let over = Arc::new(AtomicBool::new(false));
    let watch = ended_early(data, its, over.clone());
    let begun = Instant::now();
    let said = restore(&["--project", BLOG, "--newest", "--replace", "--yes"]);
    println!("TIME restore-disk --replace: {:.1?}", begun.elapsed());
    over.store(true, Ordering::Relaxed);
    assert!(
        !watch.join().unwrap(),
        "its VM was ended before there was a copy"
    );

    // Its VM is gone, and what was only that VM's. Its network device is the slot's, and the next start's.
    assert!(!Path::new(&format!("/proc/{its}/fd/0")).exists(), "it runs");
    assert!(!Path::new(LEAF).with_file_name(BLOG).exists(), "its cgroup");
    let jails = jkbase_common::vm_paths::jails(data, crate::vm_identity::VmRole::Mail);
    for release in std::fs::read_dir(jails).unwrap().flatten() {
        assert!(!release.path().join(BLOG).exists(), "its chroot");
    }
    assert!(machine.tap_owner(ip).is_some(), "its network device went");
    let left = world::loops_on(&disk);
    assert!(left.is_empty(), "{left:?}");
    // Nobody else's is.
    assert_eq!(vmm(), Some(neighbour), "the other project's VM");
    assert_eq!(world::loops_on(&shops), shops_on);

    // The disk it had is kept, and the copy has its name.
    let own = data.join("disk-restore").join(BLOG);
    let kept = std::fs::read_dir(&own).unwrap().flatten();
    let kept: Vec<_> = kept
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "img"))
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    let name = kept[0].file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("mail-replaced-"), "{name}");
    assert_eq!(kept[0].metadata().unwrap().ino(), was);
    let still = ruined(&kept[0]);
    println!("of the disk that is kept, {still}% is the ruin");
    assert!(still >= 90, "not with its content");
    assert_ne!(disk.metadata().unwrap().ino(), was);
    assert!(ruined(&disk) < 10, "the copy isn't in place");
    for what in [
        "its mail disk is in place",
        kept[0].to_str().unwrap(),
        "In place: blog.",
        "its mailboxes are on hold",
    ] {
        assert!(said.contains(what), "{what:?} isn't said");
    }

    let mut pass = Pass::start(data);
    in_the_hold(&mut pass, bo);
    pass.signs_in(jo).expect("the other project's client");
    pass.until("its sign-in", LONG, |p| p.signs_in(bo).is_ok());
    println!("TIME --replace to sign-in: {:.1?}", begun.elapsed());
    pass.until("its queue is let go", LONG, |p| {
        !p.facts_of(BLOG).hold_queue
    });
    pass.settles(BLOG, "its start after the hold");
    // The copy's, and what came in the hold; not the one that only the ruined disk had.
    pass.until("its mail is there", LONG, |p| {
        arrived(p, bo) == ["b-1", "b-2", "b-held"]
    });
    assert_eq!(pass.restored_of(BLOG)["cancelled"], json!([]));
    let told = pass.operators("restored blog");
    assert!(told.contains("Open again since"), "{told}");
    let ip = pass.server.ask("address blog");
    assert!(machine.fenced(ip.as_str().unwrap()), "its fence");
    assert_eq!(vmm(), Some(neighbour), "the other project's VM");
    pass
}

/// Nobody gets in and nothing arrives until the steps after the restore are through.
fn in_the_hold(pass: &mut Pass, bo: &User) {
    assert_eq!(pass.server.ask(&format!("edge b-held {BO}")), 250);
    let (begun, mut looks) = (Instant::now(), 0);
    loop {
        let [imap, smtp] = told_at_the_ports(pass, bo);
        let edge = pass.edge();
        // Asked last: if they aren't through now, all of the above was in the hold.
        let now = pass.restored_of(BLOG);
        if !now["through_unix"].is_null() {
            break;
        }
        assert!(imap.starts_with("* BYE"), "IMAP: {imap}");
        assert!(smtp.starts_with("421"), "submission: {smtp}");
        assert_eq!(edge["waiting"], 1, "a letter was let in, or lost");
        nothing_out(&edge);
        looks += 1;
        assert!(begun.elapsed() < 3 * LONG, "the steps don't end: {now}");
    }
    println!("looked at {looks} times in the hold");
    assert!(looks > 0, "over before it was looked at");
}
