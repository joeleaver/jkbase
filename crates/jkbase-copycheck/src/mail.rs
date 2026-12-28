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
//! A reason is fixed words: what the server says may quote a tenant's letters.

use crate::database::nearly_full;
use crate::http::{self, Said};
use crate::judge::Stop;
use crate::mail_log::{Files, Log};
use crate::{disk, engine, guest_root, mail_log, mount};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::net::SocketAddr;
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
/// The store begins a new log long before.
const MOST_LOG: u64 = 512 << 20;
/// What one answer of the server may be; a page is far below.
const MOST_SAID: u64 = 64 << 20;
/// The server's own limits on one page.
const IDS: usize = 5000;
const LETTERS: usize = 500;
/// The bodies read of a copy when not every one is. Others each time, so that weeks add up.
const SOME: usize = 2000;
/// What a Rust program exits with after a panic.
const PANICKED: i32 = 101;
/// The letters of the server's base32.
const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz792013";

type Hash = [u8; 32];

/// `every`: read each body, not [`SOME`].
pub fn judge(image: &Path, len: u64, every: bool, scratch: &Path) -> Result<(), Stop> {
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

fn unsure(why: impl Into<String>) -> Stop {
    Stop::CouldNotTell(why.into())
}

fn served(every: bool, scratch: &Path) -> Result<(), Stop> {
    let volume = scratch.join(MAILBOX);
    let log = judge_log(&volume.join("db"))?;
    guest_root::build(scratch)?;
    for d in ["mail-upper", "mail-work", "mailbox"] {
        std::fs::create_dir_all(scratch.join(d)).context("the scratch disk")?;
    }
    let s = scratch.display();
    let over = format!(
        "lowerdir={},upperdir={s}/mail-upper,workdir={s}/mail-work",
        volume.display()
    );
    let data = scratch.join("mailbox");
    mount("overlay", &data.display().to_string(), "overlay", 0, &over)?;
    guest_root::bind(&data, "data")?;
    Server::start(scratch, data.join("blobs"))?.judge(every)?;
    match log {
        Log::Whole => Ok(()),
        // What the server serves without that end is as it was stored, no more.
        Log::Torn(why) => Err(unsure(why)),
    }
}

/// The log of the store in `db`, beside what else there is of it.
fn judge_log(db: &Path) -> Result<Log, Stop> {
    let there = |r: std::io::Result<bool>| r.context("the store's files");
    let mut files = Files {
        manifest: there(db.join("sst/MANIFEST").try_exists())?,
        table: false,
    };
    match std::fs::read_dir(db.join("sst")) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow::Error::from(e).context("the store's tables").into()),
        Ok(entries) => {
            for e in entries {
                let name = e.context("the store's tables")?.file_name();
                files.table |= name.as_encoded_bytes().ends_with(b".sst");
            }
        }
    }
    let f = match File::open(db.join("wal.log")) {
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

/// The bodies to read: as they come, or some of all.
enum Pick {
    Every,
    Some { seen: u64, kept: Vec<Hash> },
}

impl Server {
    fn start(scratch: &Path, blobs: PathBuf) -> Result<Self> {
        let log = scratch.join("server.log");
        let out = File::create(&log)?;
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
            .env("STALWART_RECOVERY_ADMIN", ADMIN)
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        guest_root::enter(&mut cmd);
        let child = cmd.spawn().context("starting the mail server")?;
        Ok(Self {
            child,
            log,
            at: HTTP,
            blobs,
            served: false,
        })
    }

    fn judge(&mut self, every: bool) -> Result<(), Stop> {
        let judged = self.read_all(every);
        if judged.is_err()
            && let Some(status) = self.gone_within(DYING)?
        {
            // Whatever a dying server left half said is not about the copy.
            return Err(self.ended(status));
        }
        judged
    }

    fn read_all(&mut self, every: bool) -> Result<(), Stop> {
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
                self.letters("Email", json!({ "accountId": a }), &mut pick)?;
            }
            if accounts.is_empty() {
                break;
            }
        }
        // Accepted, and in nobody's mailbox yet.
        self.letters("x:QueuedMessage", json!({}), &mut pick)?;
        if let Pick::Some { kept, .. } = pick {
            kept.iter().try_for_each(|h| self.body(h))?;
        }
        Ok(())
    }

    /// Every letter of one kind, page by page: nothing changes meanwhile.
    fn letters(&self, kind: &str, of: Value, pick: &mut Pick) -> Result<(), Stop> {
        let mut place = 0;
        loop {
            let ids = self.ids(&format!("{kind}/query"), of.clone(), place)?;
            if ids.is_empty() {
                return Ok(());
            }
            place += ids.len();
            for ids in ids.chunks(LETTERS) {
                let mut args = of.clone();
                args["ids"] = json!(ids);
                args["properties"] = json!(["blobId"]);
                let said = self.call(&format!("{kind}/get"), &args)?;
                let list = said["list"].as_array().ok_or_else(odd)?;
                let named: HashSet<&str> = list.iter().filter_map(|l| l["id"].as_str()).collect();
                if ids.iter().any(|id| !named.contains(id.as_str())) {
                    return Err(bad("a letter its index lists isn't in it"));
                }
                for l in list {
                    let hash = l["blobId"].as_str().and_then(hash_of).ok_or_else(odd)?;
                    match pick {
                        Pick::Every => self.body(&hash)?,
                        Pick::Some { seen, kept } => keep(seen, kept, hash)?,
                    }
                }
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
            "urn:stalwart:jmap",
        ];
        let body = json!({ "using": using, "methodCalls": [[method, args, "0"]] });
        http::ask(self.at, AUTH, "POST", "/jmap/", &body.to_string())
    }

    fn call(&self, method: &str, args: &Value) -> Result<Value, Stop> {
        let said = self.post(method, args).context("asking the mail server")?;
        let code = said.code;
        let v: Value = serde_json::from_reader(said.body.take(MOST_SAID)).unwrap_or_default();
        let answer = &v["methodResponses"][0];
        if code == 200 && answer[0] == method {
            return Ok(answer[1].clone());
        }
        // Its own faults look the same from here: only what it found in the store's tables tells.
        Err(match says(&self.log, &DAMAGED) {
            true => bad("the mail server found its store damaged"),
            false => unsure("the mail server couldn't list what it holds"),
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
                std::fs::read(self.file(hash)).context("reading a body's file")?;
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

    /// What a server that is no more says of the copy: only one that found the store damaged, and
    /// exited by itself, says that it is bad.
    fn ended(&self, status: ExitStatus) -> Stop {
        let itself = !self.served && !matches!(status.code(), None | Some(0 | PANICKED));
        if itself && says(&self.log, &engine::NEWER) {
            return unsure("this host's mail server is too old for its store");
        }
        if itself && says(&self.log, &DAMAGED) && !says(&self.log, &engine::MACHINE) {
            return bad("the mail server that would restore it finds its store damaged");
        }
        unsure(format!("the mail server stopped ({status})"))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How the store's engine names damage it found.
const DAMAGED: [&str; 2] = ["SST corrupted", "WAL corrupted"];
/// How the server names a body that doesn't unpack.
const NOT_UNPACKED: [&str; 1] = ["store.decompress-error"];

/// Whether one of `words` is in the end of the server's log.
fn says(log: &Path, words: &[&str]) -> bool {
    let text = std::fs::read(log).unwrap_or_default();
    let tail = String::from_utf8_lossy(&text[text.len().saturating_sub(64 << 10)..]);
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

fn base32(bytes: &[u8]) -> String {
    let (mut out, mut bits, mut have) = (String::new(), 0u32, 0);
    for b in bytes {
        bits = bits << 8 | *b as u32;
        have += 8;
        while have >= 5 {
            have -= 5;
            out.push(BASE32[(bits >> have & 31) as usize] as char);
        }
    }
    if have > 0 {
        out.push(BASE32[(bits << (5 - have) & 31) as usize] as char);
    }
    out
}

/// The hash in a blob id: after its first byte.
fn hash_of(id: &str) -> Option<Hash> {
    let (mut out, mut bits, mut have) = (Vec::new(), 0u32, 0);
    for c in id.bytes() {
        bits = bits << 5 | BASE32.iter().position(|b| *b == c)? as u32;
        have += 5;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    out.get(1..33)?.try_into().ok()
}

/// A blob id that belongs to no letter, for the bytes as they were stored: by a letter's own id
/// the server may put later headers in. Reserved, for nobody, for ever; only an admin may use it.
fn blob_id(hash: &Hash) -> String {
    let mut b = vec![0x20];
    b.extend(hash);
    b.extend([0xff, 0xff, 0xff, 0xff, 0x0f]);
    b.extend([0xff; 9]);
    b.push(1);
    base32(&b)
}

#[cfg(test)]
#[path = "mail_tests.rs"]
mod tests;
