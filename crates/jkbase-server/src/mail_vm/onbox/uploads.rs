//! On-box: large letters that come in at once, a disk that is full of letters that don't end, and a VM
//! that dies meanwhile. Run as the whole life is (the header of `onbox.rs`), by the name
//! `mail_vm::onbox::uploads::what_comes_at_once_fits`; about 5 minutes.
//!
//! What the mail server has in memory for each kind of load is tested without a VM, by
//! `tools/stalwart/process-test.sh`.

use super::access::by;
use super::client::{Imap, letter};
use super::export::Pass;
use super::upgrade::room_for_copies;
use super::world::World;
use super::{input, mib, shop, vmm};
use jkbase_control::store::Store;
use std::process::Command;
use std::time::{Duration, Instant};

const LARGE: usize = 24_000_000;
const AT_ONCE: u64 = 24;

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
    // The disk goes by what is promised to the mailboxes. Nobody makes this one in the VM.
    let store = Store::open(&data.join("control.redb")).unwrap();
    let free = Default::default();
    let made = store.add_mailbox("shop", by(), "big@shop.example", Some(1 << 30), free, 5);
    made.unwrap().unwrap();
    drop(store);
    let mut pass = Pass::new(&data);
    pass.server.does("edge on");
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
    let (open, first) = filled(&pass);
    println!("{first} letters without an end fill the disk");
    assert!(first >= 5);
    let mut imap = pass.mail.imap(&ann);
    imap.select();
    imap.read(1).unwrap();
    assert_eq!(vmm(), vm, "the VM was started again");
    let killed = Command::new("kill")
        .args(["-KILL", &vm.unwrap().to_string()])
        .status();
    assert!(killed.unwrap().success());
    drop(open);
    pass.on("the VM after its death", vm);

    // Nothing of them is left, and nothing else is missing.
    let mut imap = pass.mail.imap(&ann);
    assert_eq!(imap.count(), 2);
    imap.select();
    for (nth, (n, size)) in [(0, LARGE), (1, 1 << 20)].into_iter().enumerate() {
        assert!(imap.read(nth + 1).unwrap() == letter(n, size), "letter {n}");
    }
    let (open, again) = filled(&pass);
    println!("{again} letters fill it after the VM's death");
    assert!(again >= first, "{again}");
    drop(open);
    let begun = Instant::now();
    while let Err(said) = pass.mail.append(&pass.jo, 500, LARGE) {
        assert!(begun.elapsed() < Duration::from_secs(60), "{said}");
        std::thread::sleep(Duration::from_secs(1));
    }
    pass.server.does("accounts off");
    pass.server.does("delete");
}

/// Connections that each sent all but the end of a large letter, as many as the disk has room for.
fn filled(pass: &Pass) -> (Vec<Imap>, usize) {
    let mut open = Vec::new();
    loop {
        assert!(open.len() < 60, "the disk isn't full");
        let mut imap = pass.mail.imap(&pass.jo);
        let said = imap.begin_append(open.len() as u64, LARGE, Duration::from_secs(3));
        if let Some(said) = said {
            println!("then: {}", said.trim_end());
            assert!(said.contains(" NO "), "{said}");
            let many = open.len();
            return (open, many);
        }
        open.push(imap);
    }
}
