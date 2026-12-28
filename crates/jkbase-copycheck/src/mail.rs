//! A mail VM's data disk: judged as any disk, then served by the mail server a restore on this
//! machine would run, which is asked for every account, every letter in each, and the letters'
//! bodies by the hash they are named by.
//!
//! The server runs as after a power cut in a recovery run: it answers on loopback alone, and
//! neither its queue nor any timed job runs. The disk stays as it is, mounted read-only; what the
//! server writes goes to the scratch drive over it.
//!
//! **No count comes from the mail VM.** What it said of itself would be no evidence that its
//! backup is good. What stands in for one is its log ([`crate::mail_log`]): the server opens a
//! store that lost the end of it without a word.
//!
//! First the whole store is read once ([`crate::mail_store`]). Then calendars, contacts, files and
//! what else a mailbox has are listed as letters are, by a question that makes the server decode
//! each. An entry that is gone goes unseen even if others name it: the lists are of the entries
//! there are. **A good copy's words name what was looked at** ([`Looked`]).
//!
//! **What the queue's check doesn't prove:** the server lists it by when each letter is due, and
//! such an entry may outlive its letter, which is then delivered or given up. So an entry without
//! a letter is counted, not bad, and a queued letter that was lost looks the same. Of those there
//! are, each is read as any other.
//!
//! A reason is fixed words: what the server says may quote a tenant's letters.

use crate::database::nearly_full;
use crate::http::{self, Said};
use crate::judge::Stop;
use crate::mail_log::{Files, Log};
use crate::mail_names::{Hash, base32, blob_id, hash_of};
use crate::mail_store::WholeRead;
use crate::{disk, engine, guest_root, mail_log, mail_store, mount};
use anyhow::{Context, Result};
use jkbase_common::copy_check::Good;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const HTTP: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8080);
/// `admin:check`. The server is this VM's own.
const AUTH: &str = "Basic YWRtaW46Y2hlY2s=";
const ADMIN: &str = "admin:{PLAIN}check";
/// Where the agent has the server's volume on the disk.
const MAILBOX: &str = "disk/volumes/mailbox";
const PAUSE: Duration = Duration::from_millis(100);
/// How long a dying server may take to be gone, as for [`engine`].
const DYING: Duration = Duration::from_secs(10);
/// How long a line of the server's log may come after the answer it is about.
const LATE: Duration = Duration::from_secs(1);
/// The store begins a new log long before.
const MOST_LOG: u64 = 512 << 20;
/// A list of tables is a line for each.
const MOST_LIST: u64 = 16 << 20;
/// What one answer of the server may be; a page is far below.
const MOST_SAID: u64 = 64 << 20;
/// The server's own limits on one page.
const IDS: usize = 5000;
const LETTERS: usize = 500;
/// The bodies read of a copy when not every one is. Others each time, so that weeks add up.
const SOME: usize = 2000;
/// What a Rust program exits with after a panic.
const PANICKED: i32 = 101;
/// What else a mailbox holds, each with something the server must decode the whole of it to answer.
/// Listing them reads the calendars and address books they are in.
const DECODED: [(&str, &str); 5] = [
    ("Mailbox", "name"),
    ("CalendarEvent", "title"),
    ("CalendarEventNotification", "event"),
    ("ContactCard", "name"),
    ("EmailSubmission", "sendAt"),
];
/// As [`DECODED`], of an account's few that the server gives all at once and has no query for. It
/// makes some of these where there are none.
const AT_ONCE: [(&str, &str); 3] = [
    ("Identity", "name"),
    ("ParticipantIdentity", "name"),
    ("VacationResponse", "subject"),
];

/// `every`: read each body, not [`SOME`].
pub fn judge(image: &Path, len: u64, every: bool, scratch: &Path) -> Result<Good, Stop> {
    disk::judge(image, len, scratch)?;
    match served(every, scratch) {
        Err(Stop::Bad(_)) if nearly_full(scratch) => Err(Stop::CouldNotTell(
            "the scratch disk filled up while the mail server ran".into(),
        )),
        // A drive that can't be read looks like damage too.
        Err(Stop::Bad(why)) => {
            disk::read_whole(image)?;
            Err(Stop::Bad(why))
        }
        r => r,
    }
}

fn bad(why: &str) -> Stop {
    Stop::Bad(why.into())
}

pub fn unsure(why: impl Into<String>) -> Stop {
    Stop::CouldNotTell(why.into())
}

fn served(every: bool, scratch: &Path) -> Result<Good, Stop> {
    let volume = scratch.join(MAILBOX);
    let log = judge_log(&volume.join("db"))?;
    guest_root::build(scratch)?;
    for d in ["mail-upper", "mail-work", "mailbox"] {
        std::fs::create_dir_all(scratch.join(d)).context("the scratch disk")?;
    }
    let data = scratch.join("mailbox");
    let (flags, over) = overlay(&volume, scratch);
    let at = data.display().to_string();
    mount("overlay", &at, "overlay", flags, &over)?;
    guest_root::bind(&data, "data")?;
    let whole = mail_store::read_whole(Path::new("/root"), &scratch.join("store.log"), program)?;
    let looked = Server::start(scratch, data.join("blobs"))?.judge(every)?;
    Ok(looked.told(&log, whole))
}

/// How the server gets the mailbox: what it writes goes to the scratch drive, and the mailbox
/// holds data alone.
fn overlay(volume: &Path, scratch: &Path) -> (libc::c_ulong, String) {
    let s = scratch.display();
    let over = format!(
        "lowerdir={},upperdir={s}/mail-upper,workdir={s}/mail-work",
        volume.display()
    );
    (libc::MS_NODEV | libc::MS_NOSUID | libc::MS_NOEXEC, over)
}

/// What a check looked at.
#[derive(Debug, Default, PartialEq)]
struct Looked {
    /// Each body was read, not [`SOME`].
    every: bool,
    /// Entries of the queue without a letter.
    unheld: usize,
}

impl Looked {
    fn told(&self, log: &Log, _: WholeRead) -> Good {
        let read = if self.every { "each" } else { "some" };
        let mut s = format!(
            "the whole store read; mail, calendars, contacts and files listed, \
             {read} of the letters, files and filter scripts read"
        );
        if self.unheld > 0 {
            s += &format!("; {} queue entries have no letter", self.unheld);
        }
        // No count of bytes: those left say nothing of what a cut took.
        let newest_may_be_missing = matches!(log, Log::Cut(_));
        if newest_may_be_missing {
            s += "; the newest changes may be missing, amount unknown";
        }
        Good {
            what: s,
            newest_may_be_missing,
            // All was listed too, or there would be no `Looked`.
            whole_store: true,
        }
    }
}

/// `path`, if it is a file: a pipe would never open, and a link leads anywhere.
fn open_file(path: &Path) -> std::io::Result<File> {
    let mut o = File::options();
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let f = o.read(true).custom_flags(flags).open(path)?;
    match f.metadata()?.is_file() {
        true => Ok(f),
        false => Err(std::io::Error::other("it isn't a file")),
    }
}

/// The tables the store's own list has as live, if the list is whole: of one that isn't, the server
/// says what is wrong. One of a later kind the server would call damaged.
fn live(list: &str) -> Option<Result<Vec<&str>, Stop>> {
    let at = list.rfind("crc32 ")?;
    let sum = u32::from_str_radix(list[at..].strip_prefix("crc32 ")?.trim_end(), 16).ok()?;
    if crc32fast::hash(&list.as_bytes()[..at]) != sum {
        return None;
    }
    let mut lines = list[..at].lines();
    Some(match lines.next() {
        Some("rhypedb sst manifest 1") => {
            Ok(lines.filter_map(|l| l.strip_prefix("live ")).collect())
        }
        _ => Err(unsure(
            "its list of tables is of a kind this image doesn't know",
        )),
    })
}

/// The engine opens without a table that is gone if the store's `LOCK` doesn't fit the list, as a
/// power cut can leave it: it only prints a note of it.
fn all_tables_there(list: &Path, tables: &HashSet<OsString>) -> Result<(), Stop> {
    let mut text = String::new();
    let f = open_file(list).context("the list of the store's tables")?;
    match f.take(MOST_LIST).read_to_string(&mut text) {
        Err(e) if e.kind() == ErrorKind::InvalidData => return Ok(()),
        r => r.context("reading the list of the store's tables")?,
    };
    let live = live(&text).unwrap_or(Ok(Vec::new()))?;
    match live.iter().all(|t| tables.contains(OsStr::new(t))) {
        true => Ok(()),
        false => Err(bad("a table of its store is missing")),
    }
}

/// The log of the store in `db`, beside what else there is of it.
fn judge_log(db: &Path) -> Result<Log, Stop> {
    let there = |r: std::io::Result<bool>| r.context("the store's files");
    let mut files = Files {
        manifest: there(db.join("sst/MANIFEST").try_exists())?,
        table: false,
    };
    let mut tables = HashSet::new();
    match std::fs::read_dir(db.join("sst")) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow::Error::from(e).context("the store's tables").into()),
        Ok(entries) => {
            for e in entries {
                let e = e.context("the store's tables")?;
                let name = e.file_name();
                if name.as_encoded_bytes().ends_with(b".sst")
                    && e.file_type().context("the store's tables")?.is_file()
                {
                    files.table = true;
                    tables.insert(name);
                }
            }
        }
    }
    if files.manifest {
        all_tables_there(&db.join("sst/MANIFEST"), &tables)?;
    }
    let f = match open_file(&db.join("wal.log")) {
        Err(e) if e.kind() == ErrorKind::NotFound => return mail_log::judge(None, files),
        f => f.context("the store's log")?,
    };
    let mut log = Vec::new();
    f.take(MOST_LOG + 1)
        .read_to_end(&mut log)
        .context("reading the store's log")?;
    match log.len() as u64 > MOST_LOG {
        true => Err(unsure("its log is longer than this image reads")),
        false => mail_log::judge(Some(&log), files),
    }
}

struct Server {
    child: Child,
    log: PathBuf,
    at: SocketAddr,
    blobs: PathBuf,
    /// It opened the store and answered.
    served: bool,
}

/// The mail server's program on this copy, in its own root.
fn program() -> Command {
    let mut cmd = Command::new("/opt/stalwart/bin/stalwart");
    cmd.args(["--config", "/opt/stalwart/etc/config.json"])
        .env_clear()
        .env("STALWART_HOSTNAME", "check.invalid")
        .env("STALWART_RECOVERY_MODE", "1")
        // It fetches nothing, and there is nowhere to fetch from.
        .env("STALWART_RECOVERY_MODE_OFFLINE", "1")
        .env("STALWART_RECOVERY_MODE_BIND", HTTP.ip().to_string())
        .env("STALWART_RECOVERY_MODE_PORT", HTTP.port().to_string())
        .env("STALWART_RECOVERY_MODE_LOG_LEVEL", "error")
        .env("STALWART_RECOVERY_ADMIN", ADMIN);
    guest_root::enter(&mut cmd);
    cmd
}

/// The bodies to read: as they come, or some of all.
enum Pick {
    Every,
    Some { seen: u64, kept: Vec<Hash> },
}

impl Server {
    fn start(scratch: &Path, blobs: PathBuf) -> Result<Self> {
        let log = scratch.join("server.log");
        let out = File::create(&log)?;
        let mut cmd = program();
        cmd.stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        let child = cmd.spawn().context("starting the mail server")?;
        Ok(Self {
            child,
            log,
            at: HTTP,
            blobs,
            served: false,
        })
    }

    fn judge(&mut self, every: bool) -> Result<Looked, Stop> {
        let judged = self.read_all(every);
        if judged.is_err()
            && let Some(status) = self.gone_within(DYING)?
        {
            // Whatever a dying server left half said is not about the copy.
            return Err(self.ended(status));
        }
        judged
    }

    fn read_all(&mut self, every: bool) -> Result<Looked, Stop> {
        // Any answer will do: what it says to a question comes next.
        while self
            .post("x:Account/query", &json!({ "limit": 1 }))
            .is_err()
        {
            if let Some(status) = self.child.try_wait().context("the mail server")? {
                return Err(self.ended(status));
            }
            std::thread::sleep(PAUSE);
        }
        self.served = true;
        let mut pick = match every {
            true => Pick::Every,
            false => Pick::Some {
                seen: 0,
                kept: Vec::new(),
            },
        };
        let mut place = 0;
        loop {
            let accounts = self.ids("x:Account/query", json!({}), place)?;
            place += accounts.len();
            for a in &accounts {
                let of = json!({ "accountId": a });
                if self.letters("Email", of.clone(), &mut pick)? > 0 {
                    return Err(bad("a letter its index lists isn't in it"));
                }
                if self.letters("FileNode", of.clone(), &mut pick)? > 0 {
                    return Err(bad("a file its index lists isn't in it"));
                }
                if self.letters("SieveScript", of.clone(), &mut pick)? > 0 {
                    return Err(bad("a filter script its index lists isn't in it"));
                }
                for (kind, asked) in AT_ONCE {
                    let args = json!({ "accountId": a, "ids": null, "properties": [asked] });
                    let said = self.call(&format!("{kind}/get"), &args)?;
                    said["list"].as_array().ok_or_else(odd)?;
                }
                for (kind, asked) in DECODED {
                    if self.each(kind, &of, &[asked], &mut |_| Ok(()))? > 0 {
                        return Err(bad("something its index lists isn't in it"));
                    }
                }
            }
            if accounts.is_empty() {
                break;
            }
        }
        // Accepted, and in nobody's mailbox yet.
        let unheld = self.letters("x:QueuedMessage", json!({}), &mut pick)?;
        if let Pick::Some { kept, .. } = pick {
            kept.iter().try_for_each(|h| self.body(h))?;
        }
        Ok(Looked { every, unheld })
    }

    /// Every letter, or what else has a body, of one kind. How many are listed and not held.
    fn letters(&self, kind: &str, of: Value, pick: &mut Pick) -> Result<usize, Stop> {
        let asked: &[&str] = match kind {
            "FileNode" => &["@type", "blobId"],
            _ => &["blobId"],
        };
        self.each(kind, &of, asked, &mut |l| {
            if l["blobId"].is_null() && matches!(l["@type"].as_str(), Some("Directory" | "SymLink"))
            {
                return Ok(());
            }
            let hash = l["blobId"].as_str().and_then(hash_of).ok_or_else(odd)?;
            match pick {
                Pick::Every => self.body(&hash),
                Pick::Some { seen, kept } => Ok(keep(seen, kept, hash)?),
            }
        })
    }

    /// Every object of one kind, page by page: nothing changes meanwhile. How many are listed and
    /// not held.
    fn each(
        &self,
        kind: &str,
        of: &Value,
        asked: &[&str],
        look: &mut dyn FnMut(&Value) -> Result<(), Stop>,
    ) -> Result<usize, Stop> {
        let (mut place, mut unheld) = (0, 0);
        loop {
            let ids = self.ids(&format!("{kind}/query"), of.clone(), place)?;
            if ids.is_empty() {
                return Ok(unheld);
            }
            place += ids.len();
            let mut left: Vec<&[String]> = ids.chunks(LETTERS).rev().collect();
            while let Some(ids) = left.pop() {
                let mut args = of.clone();
                args["ids"] = json!(ids);
                args["properties"] = json!(asked);
                let method = format!("{kind}/get");
                let Some(said) = self.call_unless_large(&method, &args)? else {
                    // So a server that refuses everything comes to an end too.
                    if ids.len() < 2 {
                        return Err(self.unlisted());
                    }
                    let (a, b) = ids.split_at(ids.len() / 2);
                    left.extend([b, a]);
                    continue;
                };
                let list = said["list"].as_array().ok_or_else(odd)?;
                let named: HashSet<&str> = list.iter().filter_map(|l| l["id"].as_str()).collect();
                unheld += ids.iter().filter(|id| !named.contains(id.as_str())).count();
                list.iter().try_for_each(&mut *look)?;
            }
        }
    }

    /// One page of a query's ids, from `place` on; none after the last.
    fn ids(&self, method: &str, mut args: Value, place: usize) -> Result<Vec<String>, Stop> {
        args["position"] = json!(place);
        args["limit"] = json!(IDS);
        let said = self.call(method, &args)?;
        let ids = said["ids"].as_array().ok_or_else(odd)?;
        let id = |v: &Value| v.as_str().map(String::from).ok_or_else(odd);
        ids.iter().map(id).collect()
    }

    fn post(&self, method: &str, args: &Value) -> Result<Said> {
        let using = [
            "urn:ietf:params:jmap:core",
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission",
            "urn:ietf:params:jmap:sieve",
            "urn:ietf:params:jmap:vacationresponse",
            "urn:ietf:params:jmap:calendars",
            "urn:ietf:params:jmap:contacts",
            "urn:ietf:params:jmap:filenode",
            "urn:stalwart:jmap",
        ];
        let body = json!({ "using": using, "methodCalls": [[method, args, "0"]] });
        http::ask(self.at, AUTH, "POST", "/jmap/", &body.to_string())
    }

    fn call(&self, method: &str, args: &Value) -> Result<Value, Stop> {
        self.call_unless_large(method, args)?
            .ok_or_else(|| self.unlisted())
    }

    /// `None` if the answer may be more than the server gives at once. It says so of too many ids;
    /// of what takes too much memory to answer (photos in contacts, say) only that it is
    /// unavailable, as of any fault of its own.
    fn call_unless_large(&self, method: &str, args: &Value) -> Result<Option<Value>, Stop> {
        let said = self.post(method, args).context("asking the mail server")?;
        let code = said.code;
        let v: Value = serde_json::from_reader(said.body.take(MOST_SAID)).unwrap_or_default();
        let answer = &v["methodResponses"][0];
        if code == 200 && answer[0] == method {
            return Ok(Some(answer[1].clone()));
        }
        if let Some(found) = self.found() {
            return Err(found);
        }
        match answer[1]["type"].as_str() {
            Some("requestTooLarge" | "serverUnavailable") if code == 200 => Ok(None),
            _ => Err(self.unlisted()),
        }
    }

    /// Why something couldn't be listed. The server writes its log beside its answers, not before.
    fn unlisted(&self) -> Stop {
        let end = Instant::now() + LATE;
        loop {
            if let Some(found) = self.found() {
                return found;
            }
            if Instant::now() >= end {
                return unsure("the mail server couldn't list something it holds");
            }
            std::thread::sleep(PAUSE);
        }
    }

    /// What the server's log has of the store. Its own faults have the same answers: only this tells.
    fn found(&self) -> Option<Stop> {
        let says = |words: &[&str]| says(&self.log, words);
        Some(match () {
            _ if says(&DAMAGED) => bad("the mail server found its store damaged"),
            _ if says(&NEWER_VALUE) => {
                unsure("this host's mail server is too old for what the store holds")
            }
            _ if says(&NOT_DECODED) => {
                bad("the mail server found something in its store that it can't decode")
            }
            _ if says(&NOT_OPENED) => unsure(
                "the mail server can't open something in its store: \
                 of another version, or damaged",
            ),
            _ => return None,
        })
    }

    /// Whether the body named `hash` is there, and is what it is named by.
    fn body(&self, hash: &Hash) -> Result<(), Stop> {
        let path = format!("/jmap/download/a/{}/x", blob_id(hash));
        let mut said =
            http::ask(self.at, AUTH, "GET", &path, "").context("asking the mail server")?;
        match said.code {
            200 => {
                let mut sum = blake3::Hasher::new();
                let mut buf = [0; 64 << 10];
                let mut len = 0;
                loop {
                    let n = said.body.read(&mut buf).context("reading a letter")?;
                    if n == 0 {
                        break;
                    }
                    len += n as u64;
                    sum.update(&buf[..n]);
                }
                if said.len.is_some_and(|l| l != len) {
                    return Err(unsure("the mail server stopped in the middle of a letter"));
                }
                match sum.finalize().as_bytes() == hash {
                    true => Ok(()),
                    false => Err(bad("a letter's body isn't what was stored")),
                }
            }
            // It also says so of a file it can't look at.
            404 => match std::fs::symlink_metadata(self.file(hash)) {
                Err(e) if e.kind() == ErrorKind::NotFound => Err(bad("a letter's body is missing")),
                _ => Err(unsure("the mail server didn't find a body that is there")),
            },
            500 if says(&self.log, &NOT_UNPACKED) => {
                let mut f = open_file(&self.file(hash)).context("a body's file")?;
                std::io::copy(&mut f, &mut std::io::sink()).context("reading a body's file")?;
                Err(bad("a letter's body can't be unpacked"))
            }
            code => Err(unsure(format!(
                "the mail server answered {code} to a letter"
            ))),
        }
    }

    /// Where the server keeps a body: two directories deep, by its first bytes.
    fn file(&self, hash: &Hash) -> PathBuf {
        self.blobs
            .join(format!("{:x}", hash[0]))
            .join(format!("{:x}", hash[1]))
            .join(base32(hash))
    }

    /// Its status, if it is gone or goes within `wait`.
    fn gone_within(&mut self, wait: Duration) -> Result<Option<ExitStatus>> {
        let end = Instant::now() + wait;
        loop {
            let status = self.child.try_wait().context("the mail server")?;
            if status.is_some() || Instant::now() >= end {
                return Ok(status);
            }
            std::thread::sleep(PAUSE);
        }
    }

    /// What a server that is no more says of the copy.
    fn ended(&self, status: ExitStatus) -> Stop {
        match self.served || status.code() == Some(PANICKED) {
            true => stopped(status),
            false => died(status, &self.log),
        }
    }
}

fn stopped(status: ExitStatus) -> Stop {
    unsure(format!("the mail server stopped ({status})"))
}

/// What a program that ended before its work was done says of the copy: only one that found the
/// store damaged, and exited by itself, says that it is bad. The console does so by a panic.
pub fn died(status: ExitStatus, log: &Path) -> Stop {
    let itself = !matches!(status.code(), None | Some(0));
    if itself && says(log, &engine::NEWER) {
        return unsure("this host's mail server is too old for its store");
    }
    if itself && says(log, &DAMAGED) && !says(log, &engine::MACHINE) {
        return bad("the mail server that would restore it finds its store damaged");
    }
    if itself && says(log, &NO_VERSION) {
        return unsure(
            "its store has no version: its server's first start hadn't finished, or it is lost",
        );
    }
    stopped(status)
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How the store's engine names damage it found.
const DAMAGED: [&str; 2] = ["SST corrupted", "WAL corrupted"];
/// How the server names a value it can't decode, and one packed in a way it doesn't know yet.
const NOT_DECODED: [&str; 2] = ["store.data-corruption", "store.decompress-error"];
/// How it names one that has no checksum, or has the right one, and still isn't what it expects there.
const NOT_OPENED: [&str; 1] = ["store.deserialize-error"];
const NEWER_VALUE: [&str; 1] = ["unknown compression dictionary"];
/// What the export says of a store that has no version.
const NO_VERSION: [&str; 1] = ["Could not retrieve database schema version"];
/// How the server names a body that doesn't unpack.
const NOT_UNPACKED: [&str; 1] = ["store.decompress-error"];

/// Whether one of `words` is in the end of the server's log.
fn says(log: &Path, words: &[&str]) -> bool {
    let mut text = Vec::new();
    let _ = File::open(log).and_then(|mut f| {
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(64 << 10)))?;
        f.take(64 << 10).read_to_end(&mut text)
    });
    let tail = String::from_utf8_lossy(&text);
    words.iter().any(|w| tail.contains(w))
}

fn odd() -> Stop {
    unsure("the mail server's answer isn't one this image knows")
}

/// Each letter seen is as likely as any other to be among those kept.
fn keep(seen: &mut u64, kept: &mut Vec<Hash>, hash: Hash) -> Result<()> {
    *seen += 1;
    if kept.len() < SOME {
        kept.push(hash);
        return Ok(());
    }
    let mut r = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut r)?;
    if let Some(k) = kept.get_mut((u64::from_ne_bytes(r) % *seen) as usize) {
        *k = hash;
    }
    Ok(())
}

#[cfg(test)]
#[path = "mail_tests.rs"]
mod tests;
