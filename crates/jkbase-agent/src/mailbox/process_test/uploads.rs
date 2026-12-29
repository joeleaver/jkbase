//! Letters that mail programs send over IMAP: what they take while they come in, and that nobody
//! who sends one, in whatever way, keeps others from it (docs/mail-vm.md).

use super::delivery;
use super::harness::*;
use super::memory::{Load, Text, Watch, keeps_to_it, letter};
use flate2::{Compression, FlushCompress};
use jkbase_common::mailbox::IMAP_PORT;
use jkbase_mail_admin::Delivery;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

/// Near the most a command may have.
const LARGE: usize = 40_000_000;
/// How long the others may take for one letter while somebody does their worst.
const SOON: Duration = Duration::from_secs(30);
/// A line of a letter that does something if it is taken for a command.
const EVIL: &str = "a1 CREATE evil\r\n";

fn append(text: &str) -> String {
    format!("APPEND INBOX {{{}+}}\r\n{text}", text.len())
}

fn evil(size: usize) -> String {
    let head = "From: a@elsewhere.example\r\n\r\n";
    head.to_owned() + &EVIL.repeat(size / EVIL.len())
}

async fn quota(mail: &Mail, user: &Mailbox, bytes: u64) {
    let quota = json!({"quotas": {"maxDiskQuota": bytes}});
    let update = json!({"update": {&user.account_id: quota}});
    mail.manage("x:Account/set", update).await;
}

async fn mailbox(mail: &Mail, name: &str, bytes: u64) -> Mailbox {
    let user = mail.make_mailbox(name, "customer.example").await;
    quota(mail, &user, bytes).await;
    user
}

/// Files that are open and have no name.
pub fn nameless(mail: &Mail) -> usize {
    let fds = std::fs::read_dir(format!("/proc/{}/fd", mail.pid())).unwrap();
    let targets = fds.filter_map(|fd| std::fs::read_link(fd.unwrap().path()).ok());
    let data = mail.data();
    targets
        .filter(|t| t.starts_with(data) && t.to_string_lossy().ends_with(" (deleted)"))
        .count()
}

/// The bytes of all files that have a name.
fn named_bytes(dir: &Path) -> u64 {
    let entries = std::fs::read_dir(dir).unwrap().filter_map(Result::ok);
    entries
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => named_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

pub async fn these_wait(mail: &Mail, many: usize) {
    let begun = std::time::Instant::now();
    while nameless(mail) < many {
        let files = nameless(mail);
        assert!(begun.elapsed() < Duration::from_secs(60), "{files} files");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub async fn none_nameless(mail: &Mail) {
    let begun = Instant::now();
    while nameless(mail) > 0 {
        assert!(begun.elapsed() < SOON, "{} files are left", nameless(mail));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// As [`Line::imap_as`]. `Err` if the mailbox has all the connections it may have.
async fn imap_if_free(user: &Mailbox) -> Result<Line, String> {
    let mut c = Line::open(CLIENT, IMAP_PORT).await;
    c.line().await;
    let (name, password) = user.login();
    let said = c.imap(&format!("LOGIN {name} {password}")).await;
    if said.starts_with("a1 NO [LIMIT]") {
        return Err(said);
    }
    assert!(said.contains("a1 OK"), "{said}");
    Ok(c)
}

/// A connection whose client compresses what it sends (RFC 4978) and reads nothing.
struct Compressed {
    line: Line,
    state: flate2::Compress,
}

impl Compressed {
    async fn as_user(user: &Mailbox) -> Self {
        Self::over(Line::imap_as(user).await).await
    }

    async fn over(mut line: Line) -> Self {
        assert!(line.imap("COMPRESS DEFLATE").await.contains("a1 OK"));
        let state = flate2::Compress::new(Compression::fast(), false);
        Self { line, state }
    }

    async fn send(&mut self, bytes: &[u8]) {
        let mut out = Vec::with_capacity(bytes.len() + 1024);
        let before = self.state.total_in();
        self.state
            .compress_vec(bytes, &mut out, FlushCompress::Sync)
            .unwrap();
        assert_eq!((self.state.total_in() - before) as usize, bytes.len());
        self.line.send_bytes(&out).await;
    }
}

/// One after the other: a letter by the attacker's own mailbox, by another, and from outside.
async fn others_get_in(mut own: Line, bob: &Mailbox, rounds: usize, size: usize) {
    let mut other = Line::imap_as(bob).await;
    let mut worst = Duration::ZERO;
    for n in 0..rounds {
        let text = letter(Text::Ordinary, n, size);
        for c in [&mut own, &mut other] {
            let begun = Instant::now();
            let said = c.imap(&append(&text)).await;
            assert!(said.contains("a1 OK"), "{said}");
            worst = worst.max(begun.elapsed());
        }
        let begun = Instant::now();
        let said = delivery::send("a@elsewhere.example", &bob.address, &text).await;
        assert_eq!(said, Delivery::Stored);
        worst = worst.max(begun.elapsed());
    }
    println!("others waited {worst:.1?} at most");
    assert!(worst < SOON, "{worst:?}");
}

/// Large letters over many connections at once all get in, at the first try.
pub async fn many_at_once_keep_to_the_memory(mail: &Mail) {
    let load = Load {
        text: Text::Ordinary,
        letters: 24,
        size: 24_000_000,
    };
    let user = mailbox(mail, "ann", 4 << 30).await;
    let watch = Watch::new(mail);
    load.stored(&user, load.letters).await;
    keeps_to_it(&watch, "24 of 24 MB stored");
    load.found(&user, Duration::from_secs(300)).await;
    keeps_to_it(&watch, "found");
}

/// As many connections as the host lets through, each with as much in memory as it can have, while
/// large letters are stored.
pub async fn hundreds_of_slow_connections_keep_to_the_memory(mail: &Mail) {
    let mut users = Vec::new();
    for n in 0..8 {
        users.push(mailbox(mail, &format!("slow{n}"), 4 << 30).await);
    }
    let search = format!("a1 SEARCH TEXT {{60000+}}\r\n{}", "x".repeat(59_999));
    let small = " (\\Seen) {1+}\r\nx".repeat(300);
    let pending = "y".repeat(32_000);
    let letters = format!("a1 APPEND INBOX{small} {{{LARGE}+}}\r\n{pending}");
    let storing = mailbox(mail, "storing", 4 << 30).await;
    let load = Load {
        text: Text::Ordinary,
        letters: 8,
        size: 24_000_000,
    };
    let watch = Watch::new(mail);
    for (what, begun) in [("a search", &search), ("letters", &letters)] {
        for compressed in [false, true] {
            let mut open = JoinSet::new();
            for user in &users {
                let (user, begun) = (user.clone(), begun.clone());
                open.spawn(async move {
                    let (mut plain, mut packed) = (Vec::new(), Vec::new());
                    for _ in 0..60 {
                        if compressed {
                            let mut c = Compressed::as_user(&user).await;
                            c.send(begun.as_bytes()).await;
                            packed.push(c);
                        } else {
                            let mut c = Line::imap_as(&user).await;
                            c.send_bytes(begun.as_bytes()).await;
                            plain.push(c);
                        }
                    }
                    (plain, packed)
                });
            }
            let mut open = open.join_all().await;
            load.stored(&storing, load.letters).await;
            for (plain, packed) in &mut open {
                for c in plain
                    .iter_mut()
                    .chain(packed.iter_mut().map(|c| &mut c.line))
                {
                    assert!(c.is_silent().await, "refused: {}", c.line().await);
                }
            }
            keeps_to_it(
                &watch,
                &format!("480 with {what}, compressed: {compressed}"),
            );
            drop(open);
            tokio::time::sleep(Duration::from_secs(12)).await;
        }
    }
}

/// They send as fast as anybody, all but the last byte, go, and come back. Those that have gone count
/// until the server has read what they sent, so eve may have all the connections she can have. Then
/// they try again.
pub async fn who_never_ends_a_letter_keeps_nobody_out(mail: &Mail) {
    let eve = mailbox(mail, "eve", 4 << 30).await;
    let bob = mailbox(mail, "bob", 4 << 30).await;
    let own = Line::imap_as(&eve).await;
    let (mut attack, refused) = (JoinSet::new(), Arc::new(AtomicUsize::new(0)));
    let announced = format!("a1 APPEND INBOX {{{LARGE}+}}\r\n");
    for n in 0..24 {
        let (eve, announced, refused) = (eve.clone(), announced.clone(), refused.clone());
        attack.spawn(async move {
            loop {
                let Ok(mut c) = imap_if_free(&eve).await else {
                    refused.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                if n % 3 == 0 {
                    let mut c = Compressed::over(c).await;
                    c.send(announced.as_bytes()).await;
                    let zeros = vec![0; 1_000_000];
                    for _ in 1..LARGE / zeros.len() {
                        c.send(&zeros).await;
                    }
                    c.send(&zeros[1..]).await;
                } else {
                    c.send_bytes(announced.as_bytes()).await;
                    c.send_bytes(&vec![b'x'; LARGE - 1]).await;
                }
            }
        });
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let watch = Watch::new(mail);
    others_get_in(own, &bob, 8, 5_000_000).await;
    assert_eq!(attack.len(), 24);
    assert!(attack.try_join_next().is_none(), "the attack goes on");
    attack.shutdown().await;
    println!(
        "{} times no connection was free",
        refused.load(Ordering::Relaxed)
    );
    keeps_to_it(&watch, "letters that never end");
    let begun = Instant::now();
    while let Err(said) = imap_if_free(&eve).await {
        assert!(begun.elapsed() < SOON, "{said}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(letters(&eve).await.len(), 8);
    none_nameless(mail).await;
}

/// Some say nothing any more and some hardly anything. One that is only slow gets its letter in.
pub async fn silent_and_slow_ones_keep_nobody_out(mail: &Mail) {
    let mia = mailbox(mail, "mia", 4 << 30).await;
    let noa = mailbox(mail, "noa", 4 << 30).await;
    let (own, mut slow) = (Line::imap_as(&mia).await, Line::imap_as(&mia).await);
    let theirs = letter(Text::Ordinary, 99, 24_000_000);
    let sent = format!("a1 {}\r\n", append(&theirs));
    let (begin, rest) = sent.as_bytes().split_at(300_000);

    let mut hanging = JoinSet::new();
    for n in 0..50 {
        let mia = mia.clone();
        hanging.spawn(async move {
            let mut c = Line::imap_as(&mia).await;
            c.send(&format!("a1 APPEND INBOX {{{LARGE}+}}")).await;
            c.send_bytes(&[b'x'; 1_000_000]).await;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if n % 2 == 0 {
                    c.send_bytes(b"x").await;
                }
            }
        });
    }
    let slowly = async {
        for some in begin.chunks(10_000) {
            slow.send_bytes(some).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        slow.send_bytes(rest).await;
        slow.line().await
    };
    let (said, ()) = tokio::join!(slowly, others_get_in(own, &noa, 3, 24_000_000));
    assert!(said.contains("a1 OK"), "{said}");
    assert!(hanging.try_join_next().is_none());
    hanging.shutdown().await;
    let all = letters(&mia).await;
    assert_eq!(all.len(), 4);
    assert!(all.iter().any(|l| l.contains(&theirs)), "another letter");
    none_nameless(mail).await;
}

pub async fn nothing_of_a_refused_letter_is_a_command(mail: &Mail) {
    let user = mailbox(mail, "kim", 4 << 30).await;
    let first = append(&evil(20_000_000));
    let second = evil(30_000_000);
    let len = second.len();
    for (rest, answer) in [
        (format!(" {{{len}+}}\r\n{second}"), "a1 BAD [TOOBIG]"),
        (format!(" {{{len}}}"), "a1 BAD [TOOBIG]"),
        // Its way to say that none are to be stored (RFC 3502).
        (" {0+}\r\n".into(), "a1 BAD"),
    ] {
        let mut c = Line::imap_as(&user).await;
        let said = c.imap(&format!("{first}{rest}")).await;
        assert!(said.starts_with(answer), "{said}");
        nothing_came_of_it(&mut c).await;
    }
    // Where these end can't be told.
    let no_literal = format!("APPEND INBOX (\\Seen){{100000+}}\r\n{}", evil(100_000));
    for command in [format!("{first} {{x\r\n{}", evil(100_000)), no_literal] {
        let mut c = Line::imap_as(&user).await;
        let said = c.imap(&command).await;
        assert!(said.starts_with("a1 BAD"), "{said}");
        assert!(c.line().await.starts_with("* BYE"));
        assert_eq!(c.line().await, "");
    }

    // The next letter isn't asked for once the first is refused.
    let tiny = mailbox(mail, "tiny", 30_000).await;
    let mut c = Line::imap_as(&tiny).await;
    c.send("a1 APPEND INBOX {40000}").await;
    assert!(c.line().await.starts_with("+ "));
    c.send(&format!("{} {{100}}", "x".repeat(40_000))).await;
    let said = c.line().await;
    assert!(said.starts_with("a1 NO [OVERQUOTA]"), "{said}");
    nothing_came_of_it(&mut c).await;

    let mut c = Line::imap_as(&user).await;
    c.send_bytes(format!("a1 {first}").as_bytes()).await;
    drop(c);
    none_nameless(mail).await;
    nothing_came_of_it(&mut Line::imap_as(&user).await).await;
}

/// The connection goes on, and there are no letters and no new folder.
async fn nothing_came_of_it(c: &mut Line) {
    let said = c.imap("LIST \"\" evil").await;
    assert_eq!(said.trim(), "a1 OK LIST completed");
    let said = c.imap("STATUS INBOX (MESSAGES)").await;
    assert!(said.contains("(MESSAGES 0)"), "{said}");
}

/// Letters that come in count as stored ones do, for their own mailbox.
pub async fn a_full_mailbox_is_the_only_one_that_is_full(mail: &Mail) {
    let full = mailbox(mail, "full", 50_000_000).await;
    let next = mailbox(mail, "next", 50_000_000).await;
    let (mut one, mut two) = (Line::imap_as(&full).await, Line::imap_as(&full).await);
    let mut other = Line::imap_as(&next).await;
    let whole = append(&evil(30_000_000));
    one.send(&format!("a1 APPEND INBOX {{{LARGE}+}}")).await;
    one.send_bytes(&vec![b'x'; 30_000_000]).await;
    tokio::time::sleep(Duration::from_secs(3)).await;

    let said = two.imap(&whole).await;
    assert!(said.starts_with("a1 NO [OVERQUOTA]"), "{said}");
    nothing_came_of_it(&mut two).await;
    assert!(other.imap(&whole).await.contains("a1 OK"));
    drop(one);
    none_nameless(mail).await;
    assert!(two.imap(&whole).await.contains("a1 OK"));

    // It fits, until mail from outside takes the room.
    two.send(&format!("a1 APPEND INBOX {{{LARGE}+}}")).await;
    two.send_bytes(&vec![b'x'; 15_000_000]).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let text = letter(Text::Ordinary, 0, 10_000_000);
    let said = delivery::send("a@elsewhere.example", &full.address, &text).await;
    assert_eq!(said, Delivery::Stored);
    assert_eq!(nameless(mail), 1);
    // Until the next look at the room.
    tokio::time::sleep(Duration::from_secs(45)).await;
    none_nameless(mail).await;
    two.send_bytes(&vec![b'x'; 100_000]).await;
    let said = two.line().await;
    assert!(said.starts_with("a1 NO [OVERQUOTA]"), "{said}");
    two.send_bytes(&vec![b'x'; LARGE - 15_100_000]).await;
    two.send("").await;
    assert_eq!(two.imap("NOOP").await.trim(), "a1 OK NOOP completed");
}

/// A connection that has asked for more than it takes, so that its next command waits.
async fn unread(user: &Mailbox) -> Line {
    let mut c = Line::imap_as(user).await;
    assert!(c.imap("SELECT INBOX").await.contains("a1 OK"));
    c.send("f FETCH 1:* BODY.PEEK[]").await;
    c.line().await;
    c
}

/// Many small letters, more together than what is on its way to a client that reads nothing.
async fn with_letters(mail: &Mail, name: &str, bytes: u64) -> Mailbox {
    let user = mailbox(mail, name, bytes).await;
    let load = Load {
        text: Text::Ordinary,
        letters: 600,
        size: 30_000,
    };
    load.stored(&user, 4).await;
    user
}

/// Commands wait behind an answer that nobody reads.
pub async fn commands_that_wait_keep_to_the_memory(mail: &Mail) {
    let user = with_letters(mail, "max", 4 << 30).await;
    let watch = Watch::new(mail);
    let mut open = Vec::new();
    for _ in 0..60 {
        let mut c = unread(&user).await;
        c.send_bytes("b NOOP x\r\n".repeat(20_000).as_bytes()).await;
        open.push(c);
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    keeps_to_it(&watch, "60 with commands that wait");
    assert_eq!(watch.connections(), open.len());
}

/// A letter that waits behind such an answer has no more right to its room than others, be it
/// whole, in the middle, or followed by another that the server has to ask for.
pub async fn a_letter_that_waits_gives_up_its_room(mail: &Mail) {
    let small = append(&letter(Text::Ordinary, 1, 20_000));
    let mut all = Vec::new();
    for (name, end) in [("lea", ""), ("leo", " {1}"), ("liv", " {9999+}\r\nx")] {
        let user = with_letters(mail, name, 60_000_000).await;
        let mut waiting = unread(&user).await;
        let begun = format!("a1 {}{end}\r\n", append(&evil(30_000_000)));
        waiting.send_bytes(begun.as_bytes()).await;
        let text = letter(Text::Ordinary, 0, 20_000_000);
        let said = delivery::send("a@elsewhere.example", &user.address, &text).await;
        assert_eq!(said, Delivery::Stored);
        let mut c = Line::imap_as(&user).await;
        let said = c.imap(&small).await;
        assert!(said.starts_with("a1 NO [OVERQUOTA]"), "{name}: {said}");
        all.push((name, waiting, c));
    }
    // Until the next look at the room.
    tokio::time::sleep(Duration::from_secs(45)).await;
    none_nameless(mail).await;
    for (name, _waiting, c) in &mut all {
        let said = c.imap(&small).await;
        assert!(said.contains("a1 OK"), "{name}: {said}");
    }
}

pub async fn a_crash_leaves_nothing_of_a_letter(mail: &mut Mail) {
    let user = mailbox(mail, "zoe", 4 << 30).await;
    let before = named_bytes(mail.data());
    let mut c = Line::imap_as(&user).await;
    c.send(&format!("a1 APPEND INBOX {{{LARGE}+}}")).await;
    c.send_bytes(&vec![b'x'; LARGE - 1]).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(nameless(mail), 1);
    mail.kill().await;
    let after = named_bytes(mail.data());
    assert!(after < before + 20_000_000, "{before} -> {after}");
    mail.serve().await;
    assert_eq!(c.line().await, "");
    let mut c = Line::imap_as(&user).await;
    nothing_came_of_it(&mut c).await;
    let said = c.imap(&append(&evil(30_000_000))).await;
    assert!(said.contains("a1 OK"), "{said}");
}
