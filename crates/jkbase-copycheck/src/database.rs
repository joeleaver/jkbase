//! A managed database's backup: unpacked, restored by the engine as the agent has it do
//! (jkbase-agent, `container_supervisor::database`), then read whole through its export.
//!
//! The engine stops quietly at a damaged record of its log, as after a crash. So a copy is good
//! only if the engine, having opened it, still holds the last version and the whole log the
//! backup says it had.

use crate::judge::Stop;
use crate::mount;
use crate::overlay::DRIVE_FAILED;
use anyhow::{Context, Result};
use jkbase_common::copy_check::{DEV_BASE, DEV_ENGINE};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::Duration;

const HTTP: &str = "127.0.0.1:4200";
/// The engine is this VM's own.
const TOKEN: &str = "check";
const PAUSE: Duration = Duration::from_millis(100);
/// One line of an export holds one object; the engine's own limits are far below.
const MAX_LINE: u64 = 256 << 20;

fn bad(why: impl std::fmt::Display) -> Stop {
    Stop::Bad(why.to_string())
}

pub fn judge(copy: File, len: u64, scratch: &Path) -> Result<(), Stop> {
    let backup = scratch.join("volumes/restore");
    unpack(copy.take(len), &backup)?;
    let manifest = manifest(&backup)?;
    let mut engine = Engine::start(scratch)?;
    let judged = engine.read_all(&manifest, &scratch.join("volumes/data"));
    match judged {
        Err(Stop::Bad(_)) if nearly_full(scratch) => Err(Stop::CouldNotTell(
            "the check's scratch disk filled up".into(),
        )),
        r => r,
    }
}

/// Marks a failing drive, which the tar reader would report as a damaged archive.
struct Watched<R>(R);

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let r = self.0.read(buf);
        r.inspect_err(|_| DRIVE_FAILED.store(true, Ordering::Relaxed))
    }
}

/// Unpack plain files and directories only: a backup has nothing else.
fn unpack(tar: impl Read, to: &Path) -> Result<(), Stop> {
    std::fs::create_dir_all(to).context("the scratch disk")?;
    let mut archive = tar::Archive::new(Watched(tar));
    let torn = |e: std::io::Error| match e.raw_os_error() {
        Some(libc::ENOSPC) => Stop::CouldNotTell("the check's scratch disk filled up".into()),
        _ => bad(format!("its archive is damaged: {e}")),
    };
    for entry in archive.entries().map_err(torn)? {
        let mut entry = entry.map_err(torn)?;
        let path = entry.path().map_err(torn)?.into_owned();
        let plain = path
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
        let kind = entry.header().entry_type();
        if !plain || !(kind.is_file() || kind.is_dir()) {
            return Err(bad("its archive holds something no backup does"));
        }
        let at = to.join(&path);
        if kind.is_dir() {
            std::fs::create_dir_all(&at).map_err(torn)?;
            continue;
        }
        if let Some(dir) = at.parent() {
            std::fs::create_dir_all(dir).map_err(torn)?;
        }
        let size = entry.size();
        let mut out = File::create_new(&at).map_err(torn)?;
        if std::io::copy(&mut entry, &mut out).map_err(torn)? != size {
            return Err(bad("its archive is cut short"));
        }
    }
    Ok(())
}

struct Manifest {
    max_version: u64,
    wal_bytes: u64,
    wal: [u8; 32],
    tables: usize,
}

/// Of the first `len` bytes, which must be there.
fn sha256(path: &Path, len: u64) -> Result<[u8; 32]> {
    let mut h = Sha256::new();
    let n = std::io::copy(&mut File::open(path)?.take(len), &mut h)?;
    anyhow::ensure!(n == len, "{} is short", path.display());
    Ok(h.finalize().into())
}

fn tables(dir: &Path) -> Result<usize> {
    let sst = std::fs::read_dir(dir.join("sst"))?;
    Ok(sst
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "sst"))
        .count())
}

/// The backup's own list of what it holds, all of it there.
fn manifest(dir: &Path) -> Result<Manifest, Stop> {
    let text = std::fs::read(dir.join("MANIFEST.json"))
        .map_err(|_| bad("it has no manifest, which is written last"))?;
    let v: Value = serde_json::from_slice(&text).map_err(|e| bad(format!("its manifest: {e}")))?;
    let format = v["format"].as_str().unwrap_or("");
    if format != "rhypedb-physical-backup-v1" {
        return Err(match format.starts_with("rhypedb-") {
            true => Stop::CouldNotTell(format!("this checker doesn't know format {format:?}")),
            false => bad("its manifest is no backup's"),
        });
    }
    let number = |k: &str| {
        let n = v[k].as_u64();
        n.ok_or_else(|| bad(format!("its manifest has no {k}")))
    };
    let names = |k: &str| -> Result<Vec<String>, Stop> {
        let list = v[k].as_array().map(|a| a.iter().map(|n| n.as_str()));
        list.and_then(|l| l.map(|n| n.map(String::from)).collect())
            .ok_or_else(|| bad(format!("its manifest has no {k}")))
    };
    let mut files = vec!["wal.log".to_string(), "schema.rhype".to_string()];
    files.extend(names("hnsw_files")?);
    files.extend(names("ssts")?.iter().map(|n| format!("sst/{n}")));
    for f in &files {
        if f.contains("..") || !dir.join(f).is_file() {
            return Err(bad(format!("it lacks {f}, which its manifest names")));
        }
    }
    let (max_version, wal_bytes) = (number("max_version")?, number("wal_bytes")?);
    let log = dir.join("wal.log");
    let len = std::fs::metadata(&log).context("wal.log")?.len();
    if len != wal_bytes {
        return Err(bad(format!(
            "its log is {len} bytes, its manifest says {wal_bytes}"
        )));
    }
    Ok(Manifest {
        max_version,
        wal_bytes,
        wal: sha256(&log, len)?,
        tables: files.iter().filter(|f| f.starts_with("sst/")).count(),
    })
}

struct Engine {
    child: Child,
    log: std::path::PathBuf,
}

impl Engine {
    /// The layers over each other as a database VM has them, and the engine restoring in there.
    fn start(scratch: &Path) -> Result<Self> {
        loopback_up()?;
        mount(DEV_BASE, "/base", "erofs", libc::MS_RDONLY, "")?;
        mount(DEV_ENGINE, "/engine", "erofs", libc::MS_RDONLY, "")?;
        for d in ["upper", "work", "volumes/data"] {
            std::fs::create_dir_all(scratch.join(d))?;
        }
        let s = scratch.display();
        let layers = format!("lowerdir=/engine:/base,upperdir={s}/upper,workdir={s}/work");
        mount("overlay", "/root", "overlay", 0, &layers)?;
        for d in ["dev", "proc", "tmp", "volumes"] {
            std::fs::create_dir_all(Path::new("/root").join(d))?;
        }
        let bind = |from: &str, to: &str| mount(from, to, "", libc::MS_BIND, "");
        bind("/dev", "/root/dev")?;
        bind("/proc", "/root/proc")?;
        bind(&format!("{s}/volumes"), "/root/volumes")?;
        let log = scratch.join("engine.log");
        let out = File::create(&log)?;
        let mut cmd = Command::new("/opt/rhypedb/bin/rhypedb-server");
        cmd.args(["--data-dir", "/volumes/data"])
            .args(["--schema", "/volumes/restore/schema.rhype"])
            .args(["--listen", HTTP, "--tcp-listen", "127.0.0.1:4201"])
            .env_clear()
            .env("RHYPEDB_ADMIN_TOKEN", TOKEN)
            .env("RHYPEDB_RESTORE_FROM", "/volumes/restore")
            .env("RHYPEDB_RESTORE_FROM_FORCE", "1")
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        // SAFETY: chroot and chdir only, both async-signal-safe, on static strings.
        unsafe {
            cmd.pre_exec(|| {
                if libc::chroot(c"/root".as_ptr()) != 0 || libc::chdir(c"/".as_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().context("starting the database engine")?;
        Ok(Self { child, log })
    }

    fn read_all(&mut self, m: &Manifest, data: &Path) -> Result<(), Stop> {
        while !matches!(self.ask("GET", "/health", ""), Ok((200, _))) {
            self.alive()?;
            std::thread::sleep(PAUSE);
        }
        self.kept_the_log(m, data)?;
        // 409 while the engine finishes a migration the backup was taken in.
        let export = loop {
            match self.ask("GET", "/admin/export/stream", "") {
                Ok((200, body)) => break body,
                Ok((409, _)) => std::thread::sleep(PAUSE * 10),
                other => {
                    self.alive()?;
                    return Err(unexpected("the export", other.map(|(code, _)| code)));
                }
            }
            self.alive()?;
        };
        let read = whole_export(export);
        self.alive()?;
        read?;
        // The backup the engine now makes of it: hard links, so nearly free.
        let (code, body) = self
            .ask("POST", "/admin/backup", r#"{"dest":"/volumes"}"#)
            .context("asking the engine for a backup")?;
        let again: Value = serde_json::from_reader(body.take(MAX_LINE)).unwrap_or_default();
        let Some(held) = again["manifest"]["max_version"].as_u64() else {
            self.alive()?;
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

    /// One request, over HTTP/1.0 so that the body is simply what follows.
    fn ask(&self, method: &str, path: &str, body: &str) -> Result<(u16, BufReader<TcpStream>)> {
        let mut s = TcpStream::connect(HTTP)?;
        write!(
            s,
            "{method} {path} HTTP/1.0\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
        let mut r = BufReader::with_capacity(1 << 20, s);
        let mut line = String::new();
        r.by_ref().take(1024).read_line(&mut line)?;
        let code = line.split(' ').nth(1).and_then(|c| c.parse().ok());
        loop {
            let mut header = String::new();
            let n = r.by_ref().take(64 << 10).read_line(&mut header)?;
            if n == 0 || header.trim_end().is_empty() {
                break;
            }
        }
        Ok((code.context("not an HTTP answer")?, r))
    }

    /// An engine that gave up says the copy is bad; one that was killed says nothing.
    fn alive(&mut self) -> Result<(), Stop> {
        let Some(status) = self.child.try_wait().context("the engine")? else {
            return Ok(());
        };
        if status.signal() == Some(libc::SIGKILL) {
            return Err(Stop::CouldNotTell("the engine ran out of memory".into()));
        }
        Err(bad(format!(
            "the engine that would restore it stopped ({status}): {}",
            last_line(&self.log)
        )))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn unexpected(what: &str, code: Result<u16>) -> Stop {
    match code {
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

fn nearly_full(at: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(at.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: an all-zero statvfs is a valid value; path and struct outlive the call.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::statvfs(path.as_ptr(), &mut st) };
    r != 0 || st.f_bavail * st.f_frsize < 16 << 20
}

/// Bring `lo` up; there is no other interface.
fn loopback_up() -> Result<()> {
    // SAFETY: a zeroed ifreq is valid; the descriptor is ours and closed here.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        anyhow::ensure!(fd >= 0, "no socket: {}", std::io::Error::last_os_error());
        let mut r: libc::ifreq = std::mem::zeroed();
        r.ifr_name[0] = b'l' as libc::c_char;
        r.ifr_name[1] = b'o' as libc::c_char;
        r.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        let done = libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &r);
        let e = std::io::Error::last_os_error();
        libc::close(fd);
        anyhow::ensure!(done == 0, "no loopback: {e}");
    }
    Ok(())
}

#[cfg(test)]
#[path = "database_tests.rs"]
mod tests;
