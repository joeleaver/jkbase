//! A managed database's backup: unpacked, restored by the engine as the agent has it do
//! (jkbase-agent, `container_supervisor::database`), then read whole through its export.
//!
//! The engine stops quietly at a damaged record of its log, as after a crash. So a copy is good
//! only if the engine, having opened it, still holds the last version and the whole log the
//! backup says it had.

use crate::engine::Engine;
use crate::judge::Stop;
use crate::overlay::DRIVE_FAILED;
use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};
use std::sync::atomic::Ordering;

pub fn bad(why: impl std::fmt::Display) -> Stop {
    Stop::Bad(why.to_string())
}

pub fn judge(copy: File, len: u64, scratch: &Path) -> Result<(), Stop> {
    let backup = scratch.join("volumes/restore");
    unpack(copy.take(len), &backup)?;
    let manifest = manifest(&backup)?;
    let mut engine = Engine::start(scratch)?;
    let judged = engine.judge(&manifest, &scratch.join("volumes/data"));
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

pub struct Manifest {
    pub max_version: u64,
    pub wal_bytes: u64,
    pub wal: [u8; 32],
    pub tables: usize,
}

/// Of the first `len` bytes, which must be there.
pub fn sha256(path: &Path, len: u64) -> Result<[u8; 32]> {
    let mut h = Sha256::new();
    let n = std::io::copy(&mut File::open(path)?.take(len), &mut h)?;
    anyhow::ensure!(n == len, "{} is short", path.display());
    Ok(h.finalize().into())
}

/// How many tables are in `dir`. A restore loads every one that is there, listed or not.
pub fn tables(dir: &Path) -> Result<usize> {
    let sst = dir.join("sst");
    if !sst.is_dir() {
        return Ok(0);
    }
    let mut n = 0;
    for e in std::fs::read_dir(sst)? {
        n += e?.path().extension().is_some_and(|x| x == "sst") as usize;
    }
    Ok(n)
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
    let listed: BTreeSet<String> = names("ssts")?.into_iter().collect();
    files.extend(listed.iter().map(|n| format!("sst/{n}")));
    for f in &files {
        if f.contains("..") || !dir.join(f).is_file() {
            return Err(bad(format!("it lacks {f}, which its manifest names")));
        }
    }
    if tables(dir)? != listed.len() {
        return Err(Stop::CouldNotTell(
            "it holds a table its manifest doesn't list, which a restore would load".into(),
        ));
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
        tables: listed.len(),
    })
}

pub fn nearly_full(at: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(at.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: an all-zero statvfs is a valid value; path and struct outlive the call.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::statvfs(path.as_ptr(), &mut st) };
    r != 0 || st.f_bavail * st.f_frsize < 16 << 20
}

#[cfg(test)]
#[path = "database_tests.rs"]
pub(crate) mod tests;
