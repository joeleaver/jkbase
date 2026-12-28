//! How much memory the program takes for letters: storing them, finding their words, deleting them.
//! The mail VM has 512 MiB for all it does (design §3.5).

use super::delivery;
use super::harness::*;
use jkbase_common::mailbox::IMAP_PORT;
use jkbase_mail_admin::Delivery;
use serde_json::json;
use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// What a letter's text is made of.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Text {
    /// Words as often as a language has them, out of 30,000.
    Ordinary,
    /// Base64 of noise: nearly every word is new.
    Noise,
    /// Short words, none twice: the most of them that fit.
    Distinct,
    /// Signs of a script without spaces.
    Han,
}

/// What a client does with its letters.
pub struct Load {
    pub text: Text,
    pub letters: usize,
    pub size: usize,
}

struct Dice(u64);

impl Dice {
    fn throw(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn name(n: usize) -> String {
    format!("letter{n}x")
}

/// A word that is in every letter.
const ALL: &str = "everyletter";

/// Letter `n`, which has its [`name`] among its first words and in no other.
pub fn letter(text: Text, n: usize, size: usize) -> String {
    let mut dice = Dice((n as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut out = format!(
        "From: a@elsewhere.example\r\nSubject: load\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\n{} {ALL}\r\n",
        name(n)
    );
    let mut line = out.len();
    let mut count = n as u64 * 1_000_003;
    while out.len() < size {
        match text {
            Text::Ordinary => {
                // The k-th word comes about 1/k as often as the first.
                let k = 30_000f64.powf(dice.throw() as f64 / u64::MAX as f64) as u64;
                let mut k = k.wrapping_mul(7919) % 30_011 + 26;
                while k > 0 {
                    out.push(char::from(b'a' + (k % 26) as u8));
                    out.push(char::from(b"aeiou"[(k % 5) as usize]));
                    k /= 26;
                }
                out.push(' ');
            }
            Text::Noise => {
                use base64::Engine;
                let bytes = dice.throw().to_le_bytes();
                out += &base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes);
            }
            Text::Distinct => {
                count += 1;
                let mut k = count;
                while k > 0 {
                    out.push(char::from(b"abcdefghijklmnopqrstuvwxyz"[(k % 26) as usize]));
                    k /= 26;
                }
                out.push(' ');
            }
            Text::Han => {
                out.push(char::from_u32(0x4E00 + (dice.throw() % 20_000) as u32).unwrap());
            }
        }
        if out.len() - line > 70 {
            out += "\r\n";
            line = out.len();
        }
    }
    out
}

/// Watches what the program holds: its own pages, without the files it has mapped.
pub struct Watch {
    pid: u32,
    over: Arc<AtomicBool>,
    most: Arc<AtomicUsize>,
}

fn held(pid: u32) -> Option<usize> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|l| l.starts_with("RssAnon:"))?;
    let kib: usize = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib >> 10)
}

impl Watch {
    pub fn new(mail: &Mail) -> Self {
        let (over, most) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        let watch = Self {
            pid: mail.pid(),
            over: over.clone(),
            most: most.clone(),
        };
        let pid = watch.pid;
        std::thread::spawn(move || {
            while !over.load(Ordering::Relaxed) {
                most.fetch_max(held(pid).unwrap_or(0), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        watch
    }

    /// How many mail programs are connected, with neither side having ended it. The sockets the
    /// program listens on, and any it has for itself, are none of them.
    pub fn connections(&self) -> usize {
        let table = std::fs::read_to_string(format!("/proc/{}/net/tcp", self.pid));
        established(&table.expect("the program runs"), IMAP_PORT)
    }

    /// The most since the last call of [`Self::most`], in MiB.
    pub fn so_far(&self) -> usize {
        self.most.load(Ordering::Relaxed)
    }

    /// The most since the last call, and what it is now, in MiB.
    pub fn most(&self) -> (usize, usize) {
        let now = held(self.pid).expect("the program runs");
        (self.most.swap(now, Ordering::Relaxed).max(now), now)
    }
}

/// Of the connections in `table`, as `/proc/net/tcp` has them, the open ones to the local `port`.
fn established(table: &str, port: u16) -> usize {
    const ESTABLISHED: &str = "01";
    let port = format!(":{port:04X}");
    let rows = table.lines().skip(1).map(|row| row.split_whitespace());
    rows.filter(|row| {
        let mut row = row.clone().skip(1);
        let (local, _, state) = (row.next(), row.next(), row.next());
        local.is_some_and(|local| local.ends_with(&port)) && state == Some(ESTABLISHED)
    })
    .count()
}

#[test]
fn only_open_connections_of_mail_programs_count() {
    let row = |local: &str, other: &str, state: &str| {
        format!("   0: 020010AC:{local} 010010AC:{other} {state} 00000000:00000000 00:0 0 0 0 7\n")
    };
    let table = [
        "  sl  local_address rem_address   st tx_queue rx_queue\n".to_string(),
        row("0477", "0000", "0A"),
        row("0477", "C350", "01"),
        row("0477", "C351", "01"),
        // The client's end, one it has closed, one the server has closed, and another port's.
        row("C350", "0477", "01"),
        row("0477", "C352", "08"),
        row("0477", "C353", "04"),
        row("1F90", "C354", "01"),
    ];
    assert_eq!(IMAP_PORT, 0x477);
    assert_eq!(established(&table.concat(), IMAP_PORT), 2);
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
    }
}

pub async fn room(mail: &Mail, user: &Mailbox) {
    let quota = json!({"quotas": {"maxDiskQuota": 4u64 << 30}});
    mail.manage(
        "x:Account/set",
        json!({"update": {&user.account_id: quota}}),
    )
    .await;
}

impl Load {
    /// By a mail program, over so many connections at once, a command for each MiB.
    pub async fn stored(&self, user: &Mailbox, connections: usize) {
        let share = |n| (n..self.letters).step_by(connections).collect();
        let all = (0..connections).map(|n| self.appended(user, share(n)));
        futures_util::future::join_all(all).await;
    }

    async fn appended(&self, user: &Mailbox, all: Vec<usize>) {
        let mut c = Line::imap_as(user).await;
        for some in all.chunks(((1 << 20) / self.size).clamp(1, 100)) {
            let mut command = String::from("APPEND INBOX");
            for n in some {
                let text = letter(self.text, *n, self.size);
                write!(command, " {{{}+}}\r\n{text}", text.len()).unwrap();
            }
            let said = c.imap(&command).await;
            assert!(said.contains("a1 OK"), "{said}");
        }
    }

    /// From outside, by the host.
    pub async fn delivered(&self, user: &Mailbox) {
        for n in 0..self.letters {
            let text = letter(self.text, n, self.size);
            let said = delivery::send("a@elsewhere.example", &user.address, &text).await;
            assert_eq!(said, Delivery::Stored, "letter {n}");
        }
    }

    /// Every letter is in the index before `most` is over, and is found by its name, alone, in one
    /// of the folders: what comes from outside may be taken for junk. Of more than 200 that many are
    /// looked for by name, from the first to the last.
    pub async fn found(&self, user: &Mailbox, most: Duration) -> Duration {
        let begun = Instant::now();
        let mut folders = Vec::new();
        for folder in [INBOX, JUNK] {
            let mut c = Line::imap_as(user).await;
            assert!(c.imap(&format!("SELECT {folder}")).await.contains("a1 OK"));
            folders.push(c);
        }
        loop {
            let hits = hits(&mut folders, ALL).await;
            if hits == self.letters {
                break;
            }
            assert!(begun.elapsed() < most, "{hits} of {}", self.letters);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for n in (0..self.letters).step_by(self.letters.div_ceil(200)) {
            // The words of one letter get in one after the other.
            while hits(&mut folders, &name(n)).await != 1 {
                assert!(begun.elapsed() < most, "letter {n}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        begun.elapsed()
    }

    pub async fn deleted(&self, user: &Mailbox) {
        let mut c = Line::imap_as(user).await;
        for command in [
            "SELECT INBOX",
            "STORE 1:* +FLAGS.SILENT (\\Deleted)",
            "EXPUNGE",
        ] {
            let said = c.imap(command).await;
            assert!(said.contains("a1 OK"), "{command}: {said}");
        }
    }
}

async fn hits(folders: &mut [Line], word: &str) -> usize {
    let mut hits = 0;
    for c in folders {
        hits += c.search(word).await;
    }
    hits
}

impl Line {
    /// How many letters of the open folder have this word in their text.
    async fn search(&mut self, word: &str) -> usize {
        let said = self.imap(&format!("SEARCH BODY {word}")).await;
        assert!(said.contains("a1 OK"), "{said}");
        let hits = said.lines().find_map(|l| l.strip_prefix("* SEARCH"));
        hits.unwrap_or("").split_whitespace().count()
    }
}

fn number(name: &str, or: usize) -> usize {
    std::env::var(name).map_or(or, |v| v.parse().unwrap())
}

/// One load as the environment says, with what it takes.
pub async fn measured(mail: &mut Mail) {
    let text = match std::env::var("LOAD_TEXT").as_deref() {
        Ok("ordinary") => Text::Ordinary,
        Ok("distinct") => Text::Distinct,
        Ok("han") => Text::Han,
        _ => Text::Noise,
    };
    let load = Load {
        text,
        letters: number("LOAD_LETTERS", 100),
        size: number("LOAD_BYTES", 1 << 20),
    };
    let user = mail.make_mailbox("load", "customer.example").await;
    room(mail, &user).await;
    let watch = Watch::new(mail);
    println!(
        "{text:?}, {} of {}: before {:?}",
        load.letters,
        load.size,
        watch.most()
    );
    let begun = Instant::now();
    if std::env::var_os("LOAD_LMTP").is_some() {
        load.delivered(&user).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    } else {
        load.stored(&user, number("LOAD_CONNECTIONS", 1)).await;
    }
    println!("stored in {:.1?}: {:?} MiB", begun.elapsed(), watch.most());
    let found = load.found(&user, Duration::from_secs(600)).await;
    println!("found after {found:.1?} more: {:?} MiB", watch.most());
    load.deleted(&user).await;
    tokio::time::sleep(Duration::from_secs(number("LOAD_WAIT", 15) as u64)).await;
    println!("deleted: {:?} MiB", watch.most());
}

/// The most the program may hold: what 512 MiB leaves it beside the kernel, the agent and the
/// files it has mapped.
const MOST: usize = 300;

/// Letters full of new words, many times what one write to the index may hold, for two mailboxes,
/// from mail programs and from outside, with a restart while most of a mailbox isn't indexed yet.
pub async fn many_words_keep_to_it(mail: &mut Mail) {
    let by_program = Load {
        text: Text::Distinct,
        letters: 120,
        size: 1 << 20,
    };
    let from_outside = Load {
        text: Text::Noise,
        letters: 40,
        size: 1 << 20,
    };
    let ann = mail.make_mailbox("ann", "customer.example").await;
    let bob = mail.make_mailbox("bob", "customer.example").await;
    for user in [&ann, &bob] {
        room(mail, user).await;
    }

    let watch = Watch::new(mail);
    tokio::join!(by_program.stored(&ann, 3), from_outside.delivered(&bob));
    keeps_to_it(&watch, "stored");
    drop(watch);

    let mut c = Line::imap_as(&ann).await;
    assert!(c.imap("SELECT INBOX").await.contains("a1 OK"));
    let indexed = c.search(ALL).await;
    println!(
        "indexed before the restart: {indexed} of {}",
        by_program.letters
    );
    assert!(indexed <= by_program.letters / 2, "little is left to index");
    drop(c);
    mail.stop().await;
    mail.serve().await;
    let watch = Watch::new(mail);
    let most = Duration::from_secs(300);
    tokio::join!(by_program.found(&ann, most), from_outside.found(&bob, most));
    keeps_to_it(&watch, "found");

    by_program.deleted(&ann).await;
    let mut c = Line::imap_as(&ann).await;
    assert!(c.imap("SELECT INBOX").await.contains("a1 OK"));
    assert_eq!(c.search(ALL).await, 0);
    tokio::time::sleep(Duration::from_secs(20)).await;
    keeps_to_it(&watch, "deleted");
}

pub fn keeps_to_it(watch: &Watch, what: &str) {
    let (most, now) = watch.most();
    println!("{what}: at most {most} MiB, now {now}");
    assert!(most <= MOST, "{what}: {most} MiB");
}
