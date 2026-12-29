//! The database engine in the check VM: started over the restored backup, asked for all it holds.
//!
//! Only an engine that answers, or that refuses the backup in its own words and exits, says
//! anything about the copy. One that dies says something about the machine it ran on.

use crate::database::{Manifest, bad, sha256, tables};
use crate::judge::Stop;
use crate::{guest_root, http};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const HTTP: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 4200);
/// The engine is this VM's own.
const TOKEN: &str = "check";
const PAUSE: Duration = Duration::from_millis(100);
/// How long a dying engine may take to be gone: its sockets close before it can be reaped, and
/// freeing a full memory takes a while.
const DYING: Duration = Duration::from_secs(10);
/// One line of an export holds one object; the engine's own limits are far below.
const MAX_LINE: u64 = 256 << 20;
/// What a Rust program exits with after a panic.
const PANICKED: i32 = 101;

pub struct Engine {
    child: Child,
    log: PathBuf,
    at: SocketAddr,
    /// It opened the backup and answered.
    served: bool,
    /// [`DYING`], or less in a test.
    dying: Duration,
}

impl Engine {
    /// The layers over each other as a database VM has them, and the engine restoring in there.
    pub fn start(scratch: &Path) -> Result<Self> {
        std::fs::create_dir_all(scratch.join("volumes/data"))?;
        guest_root::build(scratch)?;
        guest_root::bind(&scratch.join("volumes"), "volumes")?;
        let log = scratch.join("engine.log");
        let out = File::create(&log)?;
        let mut cmd = Command::new("/opt/rhypedb/bin/rhypedb-server");
        cmd.args(["--data-dir", "/volumes/data"])
            .args(["--schema", "/volumes/restore/schema.rhype"])
            .args([
                "--listen",
                &HTTP.to_string(),
                "--tcp-listen",
                "127.0.0.1:4201",
            ])
            .env_clear()
            .env("RHYPEDB_ADMIN_TOKEN", TOKEN)
            .env("RHYPEDB_RESTORE_FROM", "/volumes/restore")
            .env("RHYPEDB_RESTORE_FROM_FORCE", "1")
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        guest_root::enter(&mut cmd);
        let child = cmd.spawn().context("starting the database engine")?;
        Ok(Self {
            child,
            log,
            at: HTTP,
            served: false,
            dying: DYING,
        })
    }

    /// Whether the engine restored the backup and holds all of it.
    pub fn judge(&mut self, m: &Manifest, data: &Path) -> Result<(), Stop> {
        let judged = self.read_all(m, data);
        if judged.is_err()
            && let Some(status) = self.gone_within(self.dying)?
        {
            // Whatever a dying engine left half said is not about the copy.
            return Err(self.ended(status));
        }
        judged
    }

    fn read_all(&mut self, m: &Manifest, data: &Path) -> Result<(), Stop> {
        while !matches!(self.ask("GET", "/health", ""), Ok((200, _))) {
            self.alive()?;
            std::thread::sleep(PAUSE);
        }
        self.served = true;
        self.kept_the_log(m, data)?;
        // 409 while the engine finishes a migration the backup was taken in.
        let export = loop {
            match self.ask("GET", "/admin/export/stream", "") {
                Ok((200, body)) => break body,
                Ok((409, _)) => std::thread::sleep(PAUSE * 10),
                other => return Err(unexpected("the export", other.map(|(code, _)| code))),
            }
            self.alive()?;
        };
        whole_export(export)?;
        // The backup the engine now makes of it: hard links, so nearly free.
        let (code, body) = self
            .ask("POST", "/admin/backup", r#"{"dest":"/volumes"}"#)
            .context("asking the engine for a backup")?;
        let again: Value = serde_json::from_reader(body.take(MAX_LINE)).unwrap_or_default();
        let Some(held) = again["manifest"]["max_version"].as_u64() else {
            return Err(unexpected("its backup", Ok(code)));
        };
        if held < m.max_version {
            return Err(bad(format!(
                "it lost writes: the engine holds version {held}, its manifest says {}",
                m.max_version
            )));
        }
        Ok(())
    }

    /// Opening cuts the log where it stops making sense, and only appends after that.
    fn kept_the_log(&self, m: &Manifest, data: &Path) -> Result<(), Stop> {
        if sha256(&data.join("wal.log"), m.wal_bytes).ok() == Some(m.wal) {
            return Ok(());
        }
        // Unless the engine wrote it out as a table and began another.
        if tables(data)? > m.tables {
            return Err(Stop::CouldNotTell(
                "the engine replaced its log before it could be compared".into(),
            ));
        }
        Err(bad("its log is damaged: the engine dropped the end of it"))
    }

    fn ask(&self, method: &str, path: &str, body: &str) -> Result<(u16, BufReader<TcpStream>)> {
        let auth = format!("Bearer {TOKEN}");
        let said = http::ask(self.at, &auth, method, path, body)?;
        Ok((said.code, said.body))
    }

    fn alive(&mut self) -> Result<(), Stop> {
        match self.child.try_wait().context("the engine")? {
            None => Ok(()),
            Some(status) => Err(self.ended(status)),
        }
    }

    /// Its status, if it is gone or goes within `wait`.
    fn gone_within(&mut self, wait: Duration) -> Result<Option<ExitStatus>> {
        let end = Instant::now() + wait;
        loop {
            let status = self.child.try_wait().context("the engine")?;
            if status.is_some() || Instant::now() >= end {
                return Ok(status);
            }
            std::thread::sleep(PAUSE);
        }
    }

    /// What an engine that is no more says of the copy: only one that refused to open it, and
    /// exited by itself, says that it is bad.
    fn ended(&self, status: ExitStatus) -> Stop {
        let said = last_line(&self.log);
        if let Some(signal) = status.signal() {
            let memory = match signal {
                libc::SIGKILL | libc::SIGABRT => ", perhaps out of memory",
                _ => "",
            };
            return Stop::CouldNotTell(format!(
                "the engine was killed by signal {signal}{memory}: {said}"
            ));
        }
        if self.served || matches!(status.code(), None | Some(0 | PANICKED)) {
            return Stop::CouldNotTell(format!("the engine stopped ({status}): {said}"));
        }
        if NEWER.iter().any(|n| said.contains(n)) {
            return Stop::CouldNotTell(format!("this host's engine is too old for it: {said}"));
        }
        if MACHINE.iter().any(|m| said.contains(m)) {
            return Stop::CouldNotTell(format!("the engine couldn't run: {said}"));
        }
        bad(format!(
            "the engine that would restore it stopped ({status}): {said}"
        ))
    }
}

/// How the engine refuses what a later one wrote.
pub const NEWER: [&str; 5] = [
    "unsupported version:",
    "is not supported by this binary",
    "uses record format version",
    "unknown value-kind tag",
    "unknown record type",
];

/// Errors of the check VM and its drives, as the engine prints them.
pub const MACHINE: [&str; 6] = [
    "(os error 4)",
    "(os error 5)",
    "(os error 11)",
    "(os error 12)",
    "(os error 24)",
    "(os error 28)",
];

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn unexpected(what: &str, code: Result<u16>) -> Stop {
    match code {
        Ok(503) => Stop::CouldNotTell(format!("the engine was too busy for {what}")),
        Ok(code @ 500..) => bad(format!("the engine failed at {what} ({code})")),
        Ok(code) => Stop::CouldNotTell(format!("the engine answered {code} to {what}")),
        Err(e) => Stop::CouldNotTell(format!("asking the engine for {what}: {e:#}")),
    }
}

fn last_line(log: &Path) -> String {
    let text = std::fs::read(log).unwrap_or_default();
    let tail = &text[text.len().saturating_sub(4096)..];
    let tail = String::from_utf8_lossy(tail);
    let lines = tail.lines().rev().map(str::trim);
    lines
        .into_iter()
        .find(|l| !l.is_empty())
        .unwrap_or("it said nothing")
        .chars()
        .take(500)
        .collect()
}

/// An export says at its end how many lines of each kind it has: one cut off by an error in the
/// engine has no end.
fn whole_export(mut r: impl BufRead) -> Result<(), Stop> {
    let mut counts: BTreeMap<String, [u64; 3]> = BTreeMap::new();
    let mut line = Vec::new();
    let mut first = true;
    loop {
        line.clear();
        let n = r.by_ref().take(MAX_LINE).read_until(b'\n', &mut line);
        if !matches!(n, Ok(1..)) {
            return Err(bad("the engine couldn't read all of it"));
        }
        let v: Value =
            serde_json::from_slice(&line).map_err(|_| bad("the engine couldn't read all of it"))?;
        let kind = v["kind"].as_str().unwrap_or("");
        if std::mem::take(&mut first) != (kind == "header") {
            return Err(Stop::CouldNotTell("the engine's export isn't one".into()));
        }
        let column = match kind {
            "object" => 0,
            "edge" => 1,
            "vector" => 2,
            "header" | "schema" => continue,
            "trailer" => {
                let said = v["counts"].as_object().map(|c| {
                    let n = |t: &Value, k: &str| t[k].as_u64().unwrap_or(0);
                    let row = |t| [n(t, "objects"), n(t, "edges"), n(t, "vectors")];
                    c.iter()
                        .map(|(k, t)| (k.clone(), row(t)))
                        .filter(|(_, n)| *n != [0; 3])
                        .collect::<BTreeMap<_, _>>()
                });
                let whole = v["complete"] == Value::Bool(true) && said == Some(counts);
                return match whole {
                    true => Ok(()),
                    false => Err(bad("the engine read less than it holds")),
                };
            }
            _ => {
                return Err(Stop::CouldNotTell(
                    "the engine's export is a newer one".into(),
                ));
            }
        };
        let of = v["type"].as_str().unwrap_or("").to_string();
        counts.entry(of).or_default()[column] += 1;
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
