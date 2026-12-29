//! Mail VMs' disks in the check VM, with the mail server a restore would run. The disks are made by
//! tools/keeper-check-mail-disks.sh, in `mail/`; each case has a duplicate of one, altered with debugfs.
//!
//! **A case of one's own:** [`Disk::of`], change it, [`Disk::check`].
//!
//! **What this could decide:** whether mail copies may be told good. A power cut's copy must never be
//! bad, and what is lost of a store must never be good without a word of it.

use super::*;
use Want::*;

const DB: &str = "volumes/mailbox/db";
/// rhypedb-storage's log, as its `wal.rs` has it.
const START: usize = 8;
const PUT: u8 = 1;
const COMMIT: u8 = 3;

/// A duplicate of one of the disks in `mail/`, without a journal to replay.
struct Disk<'a> {
    b: &'a mut Bench,
    sample: Sample,
}

fn sample(b: &Bench, name: &str) -> Sample {
    Sample {
        kind: CopyKind::Item(ItemKind::Mail),
        main: b.dir.join("mail").join(name),
        parts: vec![],
        seq: None,
    }
}

/// What a file beside the disks says.
fn said(b: &Bench, name: &str) -> String {
    let text = std::fs::read_to_string(b.dir.join("mail").join(name)).unwrap();
    text.trim().to_string()
}

impl<'a> Disk<'a> {
    fn of(b: &'a mut Bench, name: &str) -> Self {
        let sample = b.harmed(&sample(b, name), |_| {});
        Self { b, sample }
    }

    /// debugfs exits with 0 whatever happens: it says so when something does.
    fn debugfs(&self, commands: &str) -> &Self {
        let script = self.b.dir.join("work/script");
        std::fs::write(&script, commands).unwrap();
        let out = Command::new("debugfs")
            .args(["-w", "-f"])
            .args([&script, &self.sample.main])
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        let wrong = said.lines().skip(1).find(|l| !l.trim().is_empty());
        assert!(
            out.status.success() && wrong.is_none(),
            "{commands}: {said}"
        );
        self
    }

    fn remove(&self, path: &str) -> &Self {
        self.debugfs(&format!("rm {path}\n"))
    }

    fn read(&self, path: &str) -> Vec<u8> {
        let to = self.b.dir.join("work/file");
        self.debugfs(&format!("dump {path} {}\n", to.display()));
        std::fs::read(to).unwrap()
    }

    /// A new file in the place of `path`, root's.
    fn put(&self, path: &str, bytes: &[u8]) -> &Self {
        self.remove(path).add(path, bytes)
    }

    fn add(&self, path: &str, bytes: &[u8]) -> &Self {
        let from = self.b.dir.join("work/file");
        std::fs::write(&from, bytes).unwrap();
        let (dir, name) = path.rsplit_once('/').unwrap();
        self.debugfs(&format!(
            "cd {dir}\nwrite {} {name}\nset_inode_field {name} uid 0\nset_inode_field {name} gid 0\n",
            from.display()
        ))
    }

    /// What isn't a file in the place of `path`: `p`, or `b` or `c` and its numbers.
    fn node(&self, path: &str, what: &str) -> &Self {
        let (dir, name) = path.rsplit_once('/').unwrap();
        self.debugfs(&format!("cd {dir}\nrm {name}\nmknod {name} {what}\n"))
    }

    fn link(&self, path: &str, to: &str) -> &Self {
        let (dir, name) = path.rsplit_once('/').unwrap();
        self.debugfs(&format!("cd {dir}\nrm {name}\nsymlink {name} {to}\n"))
    }

    fn log(&self) -> Vec<u8> {
        self.read(&format!("{DB}/wal.log"))
    }

    fn put_log(&self, log: &[u8]) -> &Self {
        self.put(&format!("{DB}/wal.log"), log)
    }

    async fn check(self, what: &str, want: Want, secs: u64) -> Outcome {
        self.b.check(what, "real", &self.sample, want, secs).await
    }
}

fn word(b: &[u8], at: usize) -> usize {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize
}

/// Where each commit of `log` ends, and the last one's version.
fn commits(log: &[u8]) -> (Vec<usize>, u64) {
    let (mut at, mut ends, mut version) = (START, vec![], 0);
    while at < log.len() {
        let kind = log[at + 12];
        version = u64::from_be_bytes(log[at + 4..at + 12].try_into().unwrap());
        at += 21 + word(log, at + 13) + word(log, at + 17);
        if kind == COMMIT {
            ends.push(at);
        }
    }
    (ends, version)
}

fn record(version: u64, kind: u8, key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut b = version.to_be_bytes().to_vec();
    b.push(kind);
    b.extend((key.len() as u32).to_be_bytes());
    b.extend((value.len() as u32).to_be_bytes());
    b.extend([key, value].concat());
    [&crc32fast::hash(&b).to_be_bytes()[..], &b].concat()
}

/// `log` with a commit behind it that puts `value` under `key`, of the mail server's `subspace`.
fn with_commit(log: &[u8], subspace: u8, key: &[u8], value: &[u8]) -> Vec<u8> {
    let version = commits(log).1 + 1;
    let mut stored = vec![subspace | 0x80];
    for b in key {
        stored.push(*b);
        if *b == 0 {
            stored.push(0xff);
        }
    }
    stored.extend([0, 1]);
    let put = record(version, PUT, &stored, value);
    let footer = record(version, COMMIT, &[], &1u64.to_be_bytes());
    [log, &put, &footer].concat()
}

/// `log` with a byte changed in the last value it has for this `field` of something of this
/// `collection`, by the mail server's numbers, and the sum of its record made anew: the engine
/// finds nothing wrong.
fn altered(log: &[u8], collection: u8, field: u8) -> Vec<u8> {
    let (mut at, mut last) = (START, None);
    while at < log.len() {
        let value = at + 21 + word(log, at + 13);
        let end = value + word(log, at + 17);
        // The subspace, the account's four bytes, then these. A 0 is stored as 0 and 0xff.
        let mut key = vec![];
        let mut stored = log[at + 21..value].iter();
        while let Some(b) = stored.next() {
            key.push(*b);
            if *b == 0 {
                stored.next();
            }
        }
        if log[at + 12] == PUT
            && key[0] == b'p' | 0x80
            && key[5..].starts_with(&[collection, field])
        {
            last = Some((at, value, end));
        }
        at = end;
    }
    let (at, value, end) = last.expect("nothing of the kind in the log");
    let mut log = log.to_vec();
    log[(value + end) / 2] ^= 0x5a;
    let sum = crc32fast::hash(&log[at + 4..end]);
    log[at..at + 4].copy_from_slice(&sum.to_be_bytes());
    log
}

pub async fn cases(b: &mut Bench) {
    store_cases(b).await;
    whole_store_cases(b).await;
    log_cases(b).await;
    newer_cases(b).await;
    power_cuts(b).await;
    hostile_cases(b).await;
}

async fn store_cases(b: &mut Bench) {
    let (body, table) = (said(b, "body"), said(b, "table"));
    let d = Disk::of(b, "good");
    let said = d
        .check(
            "a mailbox",
            Says("each of the letters, files and filter scripts read"),
            DAY,
        )
        .await;
    assert!(matches!(said, Outcome::Good(g) if g.whole_store && !g.newest_may_be_missing));
    b.full = false;
    let d = Disk::of(b, "good");
    d.check(
        "  some of it read",
        Says("some of the letters, files and filter scripts read"),
        DAY,
    )
    .await;
    b.full = true;
    let d = Disk::of(b, "photos");
    let said = d
        .check("  large contacts, events and notices", Good, DAY)
        .await;
    assert!(matches!(said, Outcome::Good(g) if g.whole_store));
    // How much room those leave: printed, not judged.
    let (mem, before) = (b.mem_mib, b.failed.len());
    for less in [mem / 2, mem / 4] {
        b.mem_mib = less;
        let d = Disk::of(b, "photos");
        d.check(&format!("  in {less} MiB"), Good, DAY).await;
    }
    b.mem_mib = mem;
    b.failed.truncate(before);
    let d = Disk::of(b, "new");
    d.check("  nobody in it yet", Good, DAY).await;
    let d = Disk::of(b, "full");
    d.check("  its disk full", Good, DAY).await;

    let d = Disk::of(b, "good");
    d.remove(&table);
    d.check("  a table missing", Bad("a table"), DAY).await;
    let lock = format!("{DB}/LOCK");
    let d = Disk::of(b, "good");
    d.remove(&table).put(&lock, b"");
    d.check("  and LOCK empty", Bad("a table"), DAY).await;
    let d = Disk::of(b, "good");
    d.remove(&table).remove(&lock);
    d.check("  and LOCK gone", Bad("a table"), DAY).await;
    let d = Disk::of(b, "good");
    d.put(&lock, b"");
    d.check("  LOCK empty alone", Good, DAY).await;

    let d = Disk::of(b, "good");
    d.remove(&body);
    d.check("  a body missing", Bad("body is missing"), DAY)
        .await;
    let d = Disk::of(b, "good");
    let mut bytes = d.read(&body);
    let half = bytes.len() / 2;
    bytes[half] ^= 1;
    d.put(&body, &bytes);
    d.check("  a flipped bit in a body", Bad("body"), DAY).await;
}

/// Damage beside the mail. Listing mail finds none of it.
async fn whole_store_cases(b: &mut Bench) {
    for (what, collection, field) in [
        ("  a calendar's entry altered", 9, 50),
        ("  what it says altered", 9, 1),
        ("  a contact altered", 11, 50),
        ("  what it says altered", 11, 2),
        ("  a file's entry altered", 12, 50),
    ] {
        let d = Disk::of(b, "good");
        d.put_log(&altered(&d.log(), collection, field));
        d.check(what, Bad("can't decode"), DAY).await;
    }
    // The engine has no checksum on a table's blocks: a flipped bit in a value reads well, and is
    // told by the server's own checksum if the value has one. How a block is laid out it does
    // check. Behind the header (a name and a version) is the length of the first entry's key.
    let table = said(b, "table");
    let d = Disk::of(b, "good");
    let mut bytes = d.read(&table);
    assert_eq!(bytes[..8], *b"RSST\0\0\0\x07", "a table laid out otherwise");
    bytes[8] = 0x7f;
    d.put(&table, &bytes);
    d.check(
        "  a table's block damaged",
        Bad("finds its store damaged"),
        DAY,
    )
    .await;
}

async fn log_cases(b: &mut Bench) {
    let d = Disk::of(b, "good");
    d.remove(&format!("{DB}/wal.log"));
    d.check("  its log missing", Bad("lost its log"), DAY).await;

    let d = Disk::of(b, "good");
    let log = d.log();
    let ends = commits(&log).0;
    d.put_log(&log[..ends[ends.len() - 1] - 3]);
    d.check(
        "  its log cut short",
        Says("the newest changes may be missing"),
        DAY,
    )
    .await;

    let d = Disk::of(b, "good");
    let mut log = d.log();
    log[ends[ends.len() - 3] + 30] ^= 1;
    d.put_log(&log);
    d.check(
        "  one of its log's last commits damaged",
        Unsure("gap"),
        DAY,
    )
    .await;

    // More behind it than can have been in flight.
    let d = Disk::of(b, "good");
    let mut log = d.log();
    let middle = ends[ends.len() / 2];
    for i in 0..48u8 {
        log = with_commit(&log, b'n', &[i], &[i; 64 << 10]);
    }
    log[middle + 30] ^= 1;
    d.put_log(&log);
    d.check(
        "  its log damaged in the middle",
        Bad("log is damaged"),
        DAY,
    )
    .await;

    // The queue's name, when it is due, and the letter's id.
    let d = Disk::of(b, "good");
    let key = [&b"default\0"[..], &[0, 0, 0, 0, 0x7f, 1, 2, 3], &[7; 8]].concat();
    d.put_log(&with_commit(&d.log(), b'q', &key, &[]));
    let what = "  a queue's entry without its letter";
    d.check(what, Says("; 1 queue entries have no letter"), DAY)
        .await;
}

async fn newer_cases(b: &mut Bench) {
    let d = Disk::of(b, "good");
    d.put_log(&with_commit(&d.log(), b'u', &[0], &99u32.to_le_bytes()));
    d.check(
        "  a newer mail server's",
        Unsure("the mail server stopped"),
        DAY,
    )
    .await;
    let d = Disk::of(b, "good");
    let log = d.log();
    d.put_log(&[&log, &record(u64::MAX / 2, 9, b"k", b"v")[..]].concat());
    d.check("  a newer engine's log", Unsure("doesn't know"), DAY)
        .await;
    let d = Disk::of(b, "good");
    let list = format!("{DB}/sst/MANIFEST");
    let text = String::from_utf8(d.read(&list)).unwrap();
    let body = &text[..text.rfind("crc32 ").unwrap()];
    let body = body.replacen("manifest 1\n", "manifest 2\n", 1);
    let sum = crc32fast::hash(body.as_bytes());
    d.put(&list, format!("{body}crc32 {sum:08x}\n").as_bytes());
    d.check(
        "  a newer engine's list of tables",
        Unsure("doesn't know"),
        DAY,
    )
    .await;
}

/// Copies of a disk whose server was storing letters.
async fn power_cuts(b: &mut Bench) {
    let (mut whole, mut short, mut gap) = (0, 0, 0);
    let names = std::fs::read_dir(b.dir.join("mail")).unwrap();
    let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
    let mut cuts: Vec<String> = names.filter(|n| n.starts_with("cut-")).collect();
    cuts.sort();
    assert!(!cuts.is_empty());
    for name in cuts {
        let d = Disk::of(b, &name);
        let before = d.b.failed.len();
        let got = d.check(&format!("  a power cut ({name})"), Good, DAY).await;
        match got {
            Outcome::Good(g) if g.newest_may_be_missing => short += 1,
            Outcome::Good(_) => whole += 1,
            // As honest: it is tried again with the next copy.
            Outcome::CouldNotTell(w) if w.contains("gap near its end") => {
                gap += 1;
                b.failed.truncate(before);
            }
            _ => {}
        }
    }
    println!("     power cuts: {whole} whole logs, {short} cut short, {gap} with a gap");
}

/// What a guest that had its disk to itself could leave there. It may cost its own copy the
/// verdict, no more.
async fn hostile_cases(b: &mut Bench) {
    let body = said(b, "body");
    let log = format!("{DB}/wal.log");
    let d = Disk::of(b, "good");
    d.link(&log, "/scratch/answer");
    d.check("its log a link", Unsure("log"), DAY).await;
    let d = Disk::of(b, "good");
    d.node(&log, "p");
    d.check("  a pipe", Unsure("log"), DAY).await;
    let d = Disk::of(b, "good");
    d.node(&log, "c 1 5");
    d.check("  a device", Unsure("log"), DAY).await;
    let d = Disk::of(b, "good");
    // debugfs removes no directory: it gets another name.
    d.debugfs("link volumes/mailbox volumes/kept\nunlink volumes/mailbox\ncd volumes\nsymlink mailbox /\n");
    d.check(
        "its volume a link to the guest's root",
        Unsure("no mail store"),
        DAY,
    )
    .await;
    // The answer's drive: read through the overlay it would be a body with another hash, which is bad.
    let d = Disk::of(b, "good");
    d.node(&body, "b 254 48");
    d.check("a body a device", Unsure("answered 500"), DAY)
        .await;
    let d = Disk::of(b, "good");
    d.link(&body, "/proc/kmsg");
    d.check("  a link that never ends", Unsure(""), 90).await;
    let d = Disk::of(b, "good");
    d.node(&body, "p");
    d.check("  a pipe", Unsure("over 90 s"), 90).await;
    let d = Disk::of(b, "good");
    d.node(&format!("{DB}/LOCK"), "p");
    d.check("its LOCK a pipe", Unsure(""), 90).await;
    let d = Disk::of(b, "good");
    let answer = jkbase_common::copy_check::Answer::Bad("made up".into()).encode();
    d.add("volumes/mailbox/answer", &answer).put(&log, &answer);
    d.check("its log an answer", Bad("log's head"), DAY).await;
    let d = Disk::of(b, "good");
    d.check("the next copy", Good, DAY).await;
}

pub async fn large(b: &mut Bench) {
    for (full, what) in [
        (false, "a large mailbox, some of it read"),
        (true, "  all of it read"),
    ] {
        b.full = full;
        let d = Disk::of(b, "big");
        d.check(what, Good, DAY).await;
    }
    // As on a disk that is slow and shared, and none of it in memory: what the time limit is to allow.
    // The first is mostly the store, the second also the letters.
    for (full, what) in [
        (false, "  some of it, under the disk's cap"),
        (true, "  all of it, under the disk's cap"),
    ] {
        b.full = full;
        let d = Disk::of(b, "big");
        let of = format!("of={}", d.sample.main.display());
        let dropped = Command::new("dd")
            .args(["if=/dev/null", &of, "count=0"])
            .args(["conv=notrunc,fdatasync", "oflag=nocache"])
            .status();
        assert!(dropped.unwrap().success());
        d.b.check(what, "capped", &d.sample, Good, DAY).await;
    }
}
