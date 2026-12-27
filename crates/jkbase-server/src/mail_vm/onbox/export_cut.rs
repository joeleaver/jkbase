//! On-box: exports that don't go to their end, with a real mail VM: by a mail layer that is too old
//! for them, a server that is killed, a VM that dies or hangs, and an upgrade. Nothing is left of
//! any, and the next one is whole. About 3 minutes; run as the whole life is (the header of
//! `onbox.rs`), by the name `mail_vm::onbox::export_cut::a_cut_export_leaves_nothing`, and with
//! - `JKB_OLDER_BASELAYERS`: a layer store whose mail layer has settings before version 4
//! - `JKB_NEWER_BASELAYERS`: as for `upgrade.rs`
//!
//! `mail_vm::onbox::export_cut::a_mailbox_in_use_is_exported` is one while mail is read and comes in.
//! `mail_vm::onbox::export_cut::how_long_an_export_takes` is one of `JKB_LETTERS` letters of
//! `JKB_LETTER_BYTES` each, with its time and the server's memory.

use super::access::JO;
use super::client::Imap;
use super::export::{Pass, SOON};
use super::upgrade::room_for_copies;
use super::world::World;
use super::{Server, input, mib, shop, vmm};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LETTER: usize = 12 << 20;
/// Enough that whatever cuts an export comes in its middle.
const LETTERS: u64 = 30;
/// They come after the large ones.
const SMALL: u64 = 5000;

fn signal(signal: &str) {
    let vmm = vmm().unwrap().to_string();
    let kill = Command::new("kill").args([signal, &vmm]).status();
    assert!(kill.unwrap().success());
}

fn over(export: &Value) -> bool {
    export["state"] == "done" || export["state"] == "failed"
}

impl Pass {
    /// An export that has begun to write its archive.
    fn in_the_middle(&mut self) {
        self.begin();
        self.until("an upload", SOON, |s| s["uploads"] == 1);
        self.password_comes();
        std::thread::sleep(Duration::from_millis(100));
    }

    /// The export has failed, for this reason, and left nothing in the bucket, where `objects` were.
    fn failed(&mut self, what: &str, why: &str, objects: u64) {
        let cut = self.until(what, 5 * SOON, over);
        assert_eq!(cut["state"], "failed", "{what}");
        assert!(cut["why"].as_str().unwrap().contains(why), "{what}: {cut}");
        assert_eq!(
            (&cut["objects"], &cut["uploads"]),
            (&json!(objects), &json!(0))
        );
    }

    /// Another export goes to its end, with all of `letters`.
    fn repeats(&mut self, objects: u64) {
        self.password_goes();
        self.begin();
        let done = self.until("again", 5 * SOON, |s| !s["told"].is_null());
        assert_eq!(done["state"], "done");
        assert_eq!(
            (&done["objects"], &done["uploads"]),
            (&json!(objects), &json!(0))
        );
        self.archive((0..LETTERS).map(|n| (n, LETTER)));
        self.password_goes();
    }
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn a_cut_export_leaves_nothing() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let older = input("JKB_OLDER_BASELAYERS");
    let newer = input("JKB_NEWER_BASELAYERS");
    let world = World::new(&data);
    shop(&data);
    room_for_copies(&data, 64 << 30);

    // A mail server from before there were exports.
    world.take_layers(&older);
    let mut pass = Pass::new(&data);
    for n in 0..LETTERS {
        pass.mail.append(&pass.jo, n, LETTER).unwrap();
    }
    pass.begin();
    pass.failed("too old", "too old", 0);
    pass.password_goes();
    world.take_layers(&input("JKB_BASELAYERS"));
    let old = vmm();
    pass.server.does("upgrade");
    pass.on("upgraded for exports", old);
    pass.repeats(1);

    pass.in_the_middle();
    pass.server.kill();
    pass.next_server();
    pass.failed("the server was killed", "restarted", 1);
    pass.repeats(2);

    // The keeper finds one that hangs by itself.
    for (how, what) in [("-KILL", "the VM died"), ("-STOP", "the VM hangs")] {
        let old = vmm();
        pass.in_the_middle();
        signal(how);
        let objects = if how == "-KILL" { 2 } else { 3 };
        pass.failed(what, "mail server", objects);
        pass.on(what, old);
        pass.repeats(objects + 1);
    }

    world.take_layers(&newer);
    let old = vmm();
    pass.in_the_middle();
    pass.server.does("upgrade");
    pass.failed("an upgrade", "upgraded", 4);
    pass.on("upgraded", old);
    pass.repeats(5);

    pass.server.does("accounts off");
    pass.server.does("delete");
}

/// Somebody who reads the first letter, a large one, over and over: how often it came, and how often
/// the mail server had no memory for it.
fn reads(mut imap: Imap, stop: &AtomicBool) -> (u32, u32) {
    let (mut came, mut refused) = (0, 0);
    imap.select();
    while !stop.load(Ordering::Relaxed) {
        match imap.read(1) {
            Ok(text) => {
                assert!(text.len() >= LETTER);
                came += 1;
            }
            Err(why) => {
                assert!(why.contains("[UNAVAILABLE]"), "{why}");
                refused += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    (came, refused)
}

/// Mail is read, stored and delivered while an export runs, and it is whole all the same. The mail
/// server has memory for two or so of the large letters at a time, so the export has to wait for its
/// turn now and then.
#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn a_mailbox_in_use_is_exported() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let _world = World::new(&data);
    shop(&data);
    room_for_copies(&data, 64 << 30);
    let mut pass = Pass::new(&data);
    let folders = ["INBOX", "\"Junk Mail\""];
    let count = |imap: &mut Imap| folders.map(|f| imap.count_in(f)).iter().sum::<usize>();
    pass.server.does("edge on");
    let mut imap = pass.mail.imap(&pass.jo);
    for n in 0..LETTERS {
        imap.append(n, LETTER).unwrap();
    }
    let small: Vec<_> = (0..SMALL).map(|n| (10_000 + n, 2000)).collect();
    for some in small.chunks(100) {
        imap.append_all(some.iter().copied()).unwrap();
    }
    let had = count(&mut imap);

    let (mut rounds, mut stored, mut taken) = (0, Duration::ZERO, Duration::ZERO);
    let stop = AtomicBool::new(false);
    let reader = pass.mail.imap(&pass.jo);
    let (came, refused) = std::thread::scope(|threads| {
        let reader = threads.spawn(|| reads(reader, &stop));
        // Also when this one panics: the scope waits for the other.
        let _stops = Stops(&stop);
        pass.in_the_middle();
        while pass.server.ask("export state")["state"] == "running" {
            let begun = Instant::now();
            imap.append(1000 + rounds, 2000).unwrap();
            stored = stored.max(begun.elapsed());
            let begun = Instant::now();
            assert_eq!(pass.server.ask(&format!("edge in-{rounds}")), 250);
            taken = taken.max(begun.elapsed());
            rounds += 1;
            std::thread::sleep(Duration::from_millis(200));
        }
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap()
    });
    println!("{came} large letters read beside the export, {refused} refused");
    println!("{rounds} letters stored in {stored:.1?} at most, and taken in {taken:.1?} at most");
    let done = pass.until("told", 5 * SOON, |s| !s["told"].is_null());
    assert_eq!(done["state"], "done", "{done}");
    assert!(rounds > 1 && came > 1, "the export was over at once");
    pass.archive((0..LETTERS).map(|n| (n, LETTER)).chain(small));
    let all = had + 2 * rounds as usize;
    let begun = Instant::now();
    loop {
        let now = count(&mut imap);
        assert!(now <= all + 1, "{now} letters, not {all} and the notice");
        if now == all + 1 {
            break;
        }
        assert!(
            begun.elapsed() < 3 * SOON,
            "{now} letters, not {all} and the notice"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    pass.password_goes();
    pass.server.does("accounts off");
    pass.server.does("delete");
}

struct Stops<'a>(&'a AtomicBool);

impl Drop for Stops<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// MiB, of the process that plays the server.
fn memory(server: &Server, name: &str) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.child.id())).unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix(name)).unwrap();
    let kib = line.trim_matches([':', '\t', ' ']).split(' ').next();
    kib.unwrap().parse::<u64>().unwrap() >> 10
}

fn number(name: &str) -> usize {
    let said = std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    said.parse().expect(name)
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn how_long_an_export_takes() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let (letters, size) = (number("JKB_LETTERS"), number("JKB_LETTER_BYTES"));
    let _world = World::new(&data);
    shop(&data);
    room_for_copies(&data, 64 << 30);
    let mut pass = Pass::new(&data);
    let begun = Instant::now();
    let all: Vec<_> = (0..letters).map(|n| (n as u64, size)).collect();
    let mut imap = pass.mail.imap(&pass.jo);
    // Large ones one by one, as a mail program does.
    for some in all.chunks(((1 << 20) / size).clamp(1, 100)) {
        imap.append_all(some.iter().copied()).unwrap();
    }
    println!(
        "{letters} letters of {size} bytes stored in {:.1?}",
        begun.elapsed()
    );

    let pid = pass.server.child.id();
    let before = memory(&pass.server, "VmRSS");
    // Its peak counts from here.
    std::fs::write(Path::new("/proc").join(format!("{pid}/clear_refs")), "5").unwrap();
    let begun = Instant::now();
    pass.begin();
    let done = pass.until("over", 60 * SOON, over);
    println!(
        "{JO}: exported in {:.1?}; the server had {before} MiB and at most {} MiB meanwhile; the VM's \
         group {} MiB, at most {} MiB since its start",
        begun.elapsed(),
        memory(&pass.server, "VmHWM"),
        mib("memory.current"),
        mib("memory.peak"),
    );
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(done["letters"], letters);
    pass.archive(all.into_iter());
    pass.password_goes();
    pass.server.does("accounts off");
    pass.server.does("delete");
}
