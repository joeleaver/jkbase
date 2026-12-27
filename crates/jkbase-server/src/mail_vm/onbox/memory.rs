//! On-box: letters of nothing but new words in a real mail VM. The mail server writes its search index
//! in steps of a bounded size, so it goes on running however many come, and each letter is found by
//! its words afterwards. Run as the whole life is (the header of `onbox.rs`), by the name
//! `mail_vm::onbox::memory::letters_full_of_words_fit`; about 3 minutes. `JKB_LETTERS`,
//! `JKB_LETTER_BYTES` and `JKB_ORDINARY=1`, for text such as people write, make it another load;
//! `JKB_LOOKED_FOR` is how many of the letters are looked for.
//!
//! `mail_vm::onbox::memory::letters_from_outside_and_after_a_death_fit` is such letters from outside,
//! and a VM that dies while some aren't indexed yet.

use super::client::{Imap, letter};
use super::export::Pass;
use super::upgrade::room_for_copies;
use super::world::World;
use super::{input, mib, shop, vmm};
use std::process::Command;
use std::slice::from_mut;
use std::time::{Duration, Instant};

/// Until every letter is in the index.
const INDEXED: Duration = Duration::from_secs(600);
/// Letters looked for by a word of their own, from the first to the last.
const LOOKED_FOR: usize = 1000;

fn number(name: &str, or: usize) -> usize {
    std::env::var(name).map_or(or, |said| said.parse().expect(name))
}

/// Letter `n` as people write: few words, over and over, and one of its own.
fn ordinary(n: u64, size: usize) -> String {
    const WORDS: [&str; 16] = [
        "the", "letter", "about", "meeting", "tomorrow", "please", "house", "garden", "and",
        "invoice", "number", "friday", "thanks", "with", "again", "report",
    ];
    let mut text = format!("From: a@shop.example\r\nSubject: {n}\r\n\r\nown{n}word\r\n");
    let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    while text.len() < size {
        for _ in 0..10 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            text += WORDS[(x >> 40) as usize % WORDS.len()];
            // Endings make some 4,000 words of them.
            text.push((b'a' + ((x >> 50) % 16) as u8) as char);
            text.push((b'a' + ((x >> 56) % 16) as u8) as char);
            text.push(' ');
        }
        text += "\r\n";
    }
    text
}

/// The first longer run of letters and digits in the text: in no other letter.
fn own_word(text: &str) -> &str {
    let (_, body) = text.split_once("\r\n\r\n").unwrap();
    let mut words = body.split(|c: char| !c.is_ascii_alphanumeric());
    words
        .find(|w| w.len() >= 9 || w.starts_with("own"))
        .unwrap()
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn letters_full_of_words_fit() {
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let (letters, size) = (
        number("JKB_LETTERS", 400),
        number("JKB_LETTER_BYTES", 1 << 20),
    );
    let make = match number("JKB_ORDINARY", 0) {
        0 => letter,
        _ => ordinary,
    };
    let _world = World::new(&data);
    shop(&data);
    room_for_copies(&data, 64 << 30);
    let mut pass = Pass::new(&data);
    let vm = vmm();
    assert!(vm.is_some());

    let begun = Instant::now();
    let mut imap = pass.mail.imap(&pass.jo);
    let all: Vec<u64> = (0..letters as u64).collect();
    for some in all.chunks(((1 << 20) / size).clamp(1, 100)) {
        imap.append_texts(some.iter().map(|n| make(*n, size)))
            .unwrap();
    }
    let stored = begun.elapsed();

    let step = letters.div_ceil(number("JKB_LOOKED_FOR", LOOKED_FOR));
    imap.select();
    for n in all.iter().step_by(step) {
        found(from_mut(&mut imap), own_word(&make(*n, size)), begun);
    }
    // The last ones come last.
    found(
        from_mut(&mut imap),
        own_word(&make(letters as u64 - 1, size)),
        begun,
    );
    println!(
        "{letters} letters of {size} bytes stored in {stored:.1?}, found after {:.1?}; the VM's group \
         {} MiB, at most {} MiB since its start",
        begun.elapsed(),
        mib("memory.current"),
        mib("memory.peak"),
    );

    imap.empty().unwrap();
    std::thread::sleep(Duration::from_secs(30));
    assert_eq!(imap.count(), 0);
    assert_eq!(vmm(), vm, "the VM was started again");
    pass.server.does("accounts off");
    pass.server.does("delete");
}

#[test]
#[ignore = "on-box: root, KVM and a machine for tests; see the file's header"]
fn letters_from_outside_and_after_a_death_fit() {
    const FOLDERS: [&str; 2] = ["INBOX", "\"Junk Mail\""];
    const MIB: usize = 1 << 20;
    let data = input("JKB_DATA");
    if std::env::var_os("JKB_ONBOX_CLEAN").is_some() {
        return super::world::clean(&data);
    }
    let _world = World::new(&data);
    shop(&data);
    room_for_copies(&data, 64 << 30);
    let mut pass = Pass::new(&data);
    pass.server.does("edge on");
    let vm = vmm();
    assert!(vm.is_some());
    let says = |what: &str, begun: Instant| {
        println!(
            "{what} in {:.1?}; the VM's group {} MiB",
            begun.elapsed(),
            mib("memory.current")
        );
    };

    // Open from the start: it breaks if the mail server ends.
    let mut imap = pass.mail.imap(&pass.jo);
    let begun = Instant::now();
    let outside = 0..number("JKB_LETTERS", 150) as u64;
    for n in outside.clone() {
        // 452: too many wait at the edge, and the sender tries again.
        while pass.server.ask(&format!("edge words-{n}-{MIB}")) != 250 {
            assert!(begun.elapsed() < INDEXED, "letter {n} isn't taken");
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    let come = |imap: &mut Imap| FOLDERS.map(|f| imap.count_in(f)).iter().sum::<usize>();
    while come(&mut imap) < outside.end as usize {
        assert!(begun.elapsed() < INDEXED, "letters from outside don't come");
        std::thread::sleep(Duration::from_secs(1));
    }
    // Some may be taken for junk.
    let mut folders = FOLDERS.map(|folder| {
        let mut imap = pass.mail.imap(&pass.jo);
        imap.select_in(folder);
        imap
    });
    for n in outside {
        found(&mut folders, own_word(&letter(n, MIB)), begun);
    }
    says("letters from outside stored and found", begun);
    assert_eq!(vmm(), vm, "the VM was started again");

    imap.select();
    let before = imap.count();
    let late = 2000..2100;
    let last = own_word(&letter(late.end - 1, MIB)).to_string();
    for n in late.clone() {
        imap.append_texts([letter(n, MIB)]).unwrap();
    }
    let indexed = imap.search(&last).unwrap();
    assert_eq!(indexed, 0, "nothing is left to index");
    let killed = Command::new("kill")
        .args(["-KILL", &vm.unwrap().to_string()])
        .status();
    assert!(killed.unwrap().success());
    let begun = Instant::now();
    pass.on("the VM after its death", vm);
    let vm = vmm();
    let mut imap = pass.mail.imap(&pass.jo);
    assert_eq!(imap.count(), before + 100);
    imap.select();
    let left = late
        .clone()
        .filter(|n| imap.search(own_word(&letter(*n, MIB))).unwrap() == 0);
    println!("{} letters not indexed yet", left.count());
    for n in late {
        found(from_mut(&mut imap), own_word(&letter(n, MIB)), begun);
    }
    says("letters that weren't indexed found after a restart", begun);
    std::thread::sleep(Duration::from_secs(10));
    assert_eq!(imap.count(), before + 100);
    assert_eq!(vmm(), vm, "the VM was started again");
    pass.server.does("accounts off");
    pass.server.does("delete");
}

/// One letter in the open folders has this word. The connections break, and this fails, if the mail
/// server ends.
fn found(folders: &mut [Imap], word: &str, begun: Instant) {
    let mut hits = || -> usize { folders.iter_mut().map(|f| f.search(word).unwrap()).sum() };
    while hits() != 1 {
        assert!(begun.elapsed() < INDEXED, "{word} isn't found");
        std::thread::sleep(Duration::from_millis(500));
    }
}
