//! On-box: large letters that come in at once, a disk that is full of letters that don't end, and a VM
//! that dies meanwhile. Run as the whole life is (the header of `onbox.rs`), by the name
//! `mail_vm::onbox::uploads::what_comes_at_once_fits`; about 10 minutes.
//!
//! What the mail server has in memory for each kind of load is tested without a VM, by
//! `tools/stalwart/process-test.sh`.

use super::access::by;
use super::client::{Imap, User, letter};
use super::export::Pass;
use super::upgrade::room_for_copies;
use super::world::World;
use super::{input, mib, shop, vmm};
use jkbase_control::store::Store;
use std::os::unix::fs::MetadataExt;
use std::process::Command;
use std::time::{Duration, Instant};

const LARGE: usize = 24_000_000;
const AT_ONCE: u64 = 24;
/// Near the most a command may have.
const LARGEST: usize = 40_000_000;
/// How near to full the disk is filled.
const SMALL: usize = 2_000_000;
/// Letters that a mailbox has under way: it may have 64 connections.
const EACH: usize = 60;
/// The answer when a letter that comes in can't be written. A quota's is `[OVERQUOTA]`.
const FULL: &str = "a NO [UNAVAILABLE]";

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn what_comes_at_once_fits() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let _world = World::new(&data);
    shop(&data);
    room_for_copies(&data, 64 << 30);
    // The disk goes by what is promised to the mailboxes. Nothing comes for this one: it makes the
    // disk so large that what the server has there itself, with letters deleted since its last
    // hourly cleanup, stays well under a quarter.
    let store = Store::open(&data.join("control.redb")).unwrap();
    let free = Default::default();
    let made = store.add_mailbox("shop", by(), "big@shop.example", Some(3 << 30), free, 5);
    made.unwrap().unwrap();
    drop(store);
    let mut pass = Pass::new(&data);
    pass.server.does("edge on");
    // These mailboxes are only the mail server's: the host would take their sign-in away.
    pass.server.does("accounts off");
    let vm = vmm();
    assert!(vm.is_some());

    // One, and then many at once. Another mailbox goes on meanwhile, and mail comes in.
    let ann = pass.mail.make_mailbox("ann");
    let begun = Instant::now();
    pass.mail.append(&ann, 0, LARGE).unwrap();
    println!("one of 24 MB stored in {:.1?}", begun.elapsed());
    pass.mail.append(&ann, 1, 1 << 20).unwrap();
    let begun = Instant::now();
    std::thread::scope(|threads| {
        for some in [0..AT_ONCE / 2, AT_ONCE / 2..AT_ONCE] {
            let all: Vec<_> = some
                .map(|n| (n, pass.mail.imap(&pass.jo)))
                .map(|(n, mut imap)| threads.spawn(move || imap.append(100 + n, LARGE).unwrap()))
                .collect();
            let begun = Instant::now();
            assert_eq!(pass.mail.count(&ann), 2);
            pass.mail.append(&ann, 2, 1 << 20).unwrap();
            let mut imap = pass.mail.imap(&ann);
            imap.select();
            imap.read(3).unwrap();
            imap.delete(3).unwrap();
            println!("another mailbox meanwhile: {:.1?}", begun.elapsed());
            assert!(begun.elapsed() < Duration::from_secs(30));
            assert_eq!(pass.server.ask("edge outside-1"), 250);
            for one in all {
                one.join().unwrap();
            }
            let mut imap = pass.mail.imap(&pass.jo);
            imap.select();
            imap.empty().unwrap();
        }
    });
    println!(
        "{AT_ONCE} of 24 MB in {:.1?}; the VM's group at most {} MiB since its start",
        begun.elapsed(),
        mib("memory.peak"),
    );
    assert_eq!(vmm(), vm, "the VM was started again");

    // The disk is full of what doesn't end. Then the VM dies.
    let image = std::fs::metadata(data.join("mail/data-disks/shop.mail.img")).unwrap();
    let disk = image.len() as usize;
    println!("the disk has had {} bytes written", image.blocks() * 512);
    let users = ["eve0", "eve1", "eve2", "eve3"].map(|name| pass.mail.make_mailbox(name));
    let first = filled(&pass, &users);
    let count = first.open.len();
    println!(
        "{count} letters without an end, {} bytes, fill {}% of a disk of {disk}",
        first.bytes,
        first.bytes * 100 / disk
    );
    // Another failed write would say the same; only a full disk comes after so much.
    assert!(first.bytes > disk / 4 * 3);
    let mut imap = pass.mail.imap(&ann);
    imap.select();
    assert!(imap.read(1).unwrap() == letter(0, LARGE));
    assert_eq!(vmm(), vm, "the VM was started again");
    let killed = Command::new("kill")
        .args(["-KILL", &vm.unwrap().to_string()])
        .status();
    assert!(killed.unwrap().success());
    pass.on("the VM after its death", vm);

    // Nothing of them is left, and nothing else is missing.
    let mut imap = pass.mail.imap(&ann);
    assert_eq!(imap.count(), 2);
    imap.select();
    for (nth, (n, size)) in [(0, LARGE), (1, 1 << 20)].into_iter().enumerate() {
        assert!(imap.read(nth + 1).unwrap() == letter(n, size), "letter {n}");
    }
    for user in &users {
        assert_eq!(pass.mail.count(user), 0);
    }
    let again = filled(&pass, &users);
    println!(
        "{} bytes, {}%, fill it after the VM's death",
        again.bytes,
        again.bytes * 100 / disk
    );
    // What the server has written meanwhile takes a little.
    assert!(
        again.bytes > first.bytes / 20 * 19,
        "{} of {}",
        again.bytes,
        first.bytes
    );
    drop((first, again));
    let begun = Instant::now();
    while let Err(said) = pass.mail.append(&pass.jo, 500, LARGE) {
        assert!(begun.elapsed() < Duration::from_secs(60), "{said}");
        std::thread::sleep(Duration::from_secs(1));
    }
    pass.server.does("delete");
}

/// Letters that don't end, over connections that stay open, and what they take of the disk.
struct Filled {
    /// Each with the size of its letter.
    open: Vec<(Imap, usize)>,
    bytes: usize,
}

/// Fills the disk with letters that lack their last byte: large ones, and once there is no room for
/// another, smaller ones, until there is none for these either. No mailbox of `users` has a quota,
/// so what ends it is the disk, and the server has to say so.
fn filled(pass: &Pass, users: &[User]) -> Filled {
    let (large, small) = (letter(0, LARGEST), letter(0, SMALL));
    let mut all = Filled {
        open: Vec::new(),
        bytes: 0,
    };
    let mut text = &large;
    loop {
        let n = all.open.len();
        let user = users.get(n / EACH).expect("the disk isn't full");
        let mut imap = pass.mail.imap(user);
        // The large ones only have to come in; what one of them is told late is heard below.
        let soon = if text.len() == LARGEST { 100 } else { 3000 };
        let Some(said) = imap.begin_append(text, Duration::from_millis(soon)) else {
            all.open.push((imap, text.len()));
            all.bytes += text.len();
            continue;
        };
        println!(
            "after {n} letters, {} MB: {}",
            all.bytes / 1_000_000,
            said.trim_end()
        );
        assert!(said.starts_with(FULL), "{said}");
        // The others are still there and hold their room, but for those that were told so late.
        let was_small = text.len() == SMALL;
        all.open.retain_mut(|(imap, size)| {
            let Some(said) = imap.hears(Duration::from_millis(20)) else {
                return true;
            };
            assert!(said.starts_with(FULL), "{said}");
            all.bytes -= *size;
            false
        });
        if was_small && all.open.len() == n {
            return all;
        }
        text = &small;
    }
}
