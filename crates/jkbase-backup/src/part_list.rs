//! Part lists: how a copy names more parts than one record should hold (a project's index
//! names a segment per object, up to millions). A list is JSON Lines, one [`FileRef`] per line,
//! sealed and sent like any file under its own key, and named by the record as a
//! [`FileRole::PartList`]. Lists are immutable once sent, so later copies name them again
//! instead of resending what didn't change.
//!
//! **The reader assumes a hostile writer** (any holder of the public keys can make a record):
//! lines and entries are capped before anything is kept, unknown fields are refused, every
//! entry is held to a record's rules ([`FileRef::validate`]) and must be a `Part`, and no file
//! is named twice. Memory stays bounded by those caps whatever size the record claims.
//!
//! **Every entry carries its file's key, and not every copy of the plaintext is zeroized.**
//! Zeroized: each serialized line while writing ([`write()`], sealing) and the line being
//! parsed while reading, both preallocated so they never reallocate; and every [`FileRef`]'s
//! key itself ([`ObjectKey`] zeroizes on drop). Not zeroized: the `BufReader` and zstd
//! encoder buffers behind the seal, the zstd decoder and [`jkbase_seal::open`]'s chunk buffer
//! on opening, and the freed blocks a growing `Vec<FileRef>` leaves behind. Those hold
//! plaintext only in this process's memory, as for any file this crate seals or opens; the
//! temp files hold sealed bytes only.

use crate::record::{FileRef, FileRole};
use crate::transfer::{Sealed, TempFile, blocking, open_into, seal_reader};
use crate::{Error, Result, names};
use jkbase_pace::scratch;
use jkbase_s3::S3Client;
use jkbase_seal::{Encoding, ObjectId, ObjectKey};
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::Path;
use zeroize::Zeroizing;

/// Most entries in one list: ~15 MiB of JSON, small enough to check and rewrite in one go.
pub const MAX_ENTRIES: usize = 50_000;
/// Longest line accepted, newline excluded. An honest entry is well under 2 KiB (its version
/// id, the only open-ended field, is capped at 1 KiB).
pub const MAX_LINE: usize = 4096;

fn bad(m: impl Into<String>) -> Error {
    Error::BadRecord(format!("part list: {}", m.into()))
}

/// Refuse a list no honest server writes: empty, too long, or with an entry a reader would
/// refuse.
fn check(entries: &[FileRef]) -> Result<()> {
    if entries.is_empty() || entries.len() > MAX_ENTRIES {
        return Err(bad("names no parts, or too many"));
    }
    let mut seen = HashSet::with_capacity(entries.len());
    for f in entries {
        check_entry(f, &mut seen)?;
    }
    Ok(())
}

fn check_entry(f: &FileRef, seen: &mut HashSet<ObjectId>) -> Result<()> {
    if f.role != FileRole::Part {
        return Err(bad("an entry that isn't a part"));
    }
    f.validate()?;
    if !seen.insert(f.id) {
        return Err(bad("a part is named twice"));
    }
    Ok(())
}

/// The list as bytes, one line at a time from one zeroized buffer: no copy of the keys is left
/// in freed memory, however long the list.
struct Lines {
    entries: std::vec::IntoIter<FileRef>,
    line: Zeroizing<Vec<u8>>,
    pos: usize,
}

impl Lines {
    fn new(entries: Vec<FileRef>) -> Result<Self> {
        check(&entries)?;
        Ok(Self {
            entries: entries.into_iter(),
            // Room for any line, so serializing never reallocates (and so never leaks) it.
            line: Zeroizing::new(Vec::with_capacity(MAX_LINE + 1)),
            pos: 0,
        })
    }
}

impl Read for Lines {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.line.len() {
            let Some(f) = self.entries.next() else {
                return Ok(0);
            };
            self.line.clear();
            serde_json::to_writer(&mut *self.line, &f)?;
            if self.line.len() > MAX_LINE {
                return Err(io::Error::other(
                    "part list entry longer than a line may be",
                ));
            }
            self.line.push(b'\n');
            self.pos = 0;
        }
        let n = buf.len().min(self.line.len() - self.pos);
        buf[..n].copy_from_slice(&self.line[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Write `entries` as a part list (plaintext: the caller seals it). Refuses a list
/// [`read()`] would refuse.
pub fn write(entries: Vec<FileRef>, mut w: impl Write) -> Result<()> {
    io::copy(&mut Lines::new(entries)?, &mut w)?;
    Ok(())
}

/// Parses a part list as it is written to it, so a list is checked while it is opened and
/// never held whole. The first refusal sticks: every later write fails with it.
pub(crate) struct Parser {
    line: Zeroizing<Vec<u8>>,
    entries: Vec<FileRef>,
    seen: HashSet<ObjectId>,
    failed: Option<String>,
}

impl Parser {
    pub(crate) fn new() -> Self {
        Self {
            line: Zeroizing::new(Vec::with_capacity(MAX_LINE + 1)),
            entries: Vec::new(),
            seen: HashSet::new(),
            failed: None,
        }
    }

    fn fail(&mut self, why: String) -> io::Error {
        let e = io::Error::other(format!("bad part list: {why}"));
        self.failed = Some(why);
        e
    }

    fn take_line(&mut self) -> std::result::Result<(), String> {
        if self.entries.len() == MAX_ENTRIES {
            return Err("names too many parts".into());
        }
        let f: FileRef = serde_json::from_slice(&self.line).map_err(|e| e.to_string())?;
        check_entry(&f, &mut self.seen).map_err(|e| e.to_string())?;
        self.entries.push(f);
        self.line.clear();
        Ok(())
    }

    /// The parsed list. A last line without its newline, or no lines at all, is refused.
    pub(crate) fn finish(self) -> Result<Vec<FileRef>> {
        if let Some(why) = self.failed {
            return Err(bad(why));
        }
        if !self.line.is_empty() {
            return Err(bad("ends inside a line"));
        }
        if self.entries.is_empty() {
            return Err(bad("names no parts"));
        }
        Ok(self.entries)
    }

    /// Why the list was refused, if it was: lets a caller report that rather than the I/O
    /// error the refusal surfaced as.
    pub(crate) fn refusal(&self) -> Option<Error> {
        self.failed.as_ref().map(|why| bad(why.clone()))
    }
}

impl Write for Parser {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(why) = &self.failed {
            return Err(io::Error::other(format!("bad part list: {why}")));
        }
        let mut rest = buf;
        while !rest.is_empty() {
            let end = rest.iter().position(|&b| b == b'\n');
            let chunk = &rest[..end.unwrap_or(rest.len())];
            if self.line.len() + chunk.len() > MAX_LINE {
                return Err(self.fail("a line is too long".into()));
            }
            self.line.extend_from_slice(chunk);
            let Some(end) = end else { break };
            if let Err(why) = self.take_line() {
                return Err(self.fail(why));
            }
            rest = &rest[end + 1..];
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Read a plaintext part list, refusing anything [`write()`] wouldn't produce.
pub fn read(mut r: impl Read) -> Result<Vec<FileRef>> {
    let mut p = Parser::new();
    if let Err(e) = io::copy(&mut r, &mut p) {
        return Err(p.refusal().unwrap_or(Error::Io(e)));
    }
    p.finish()
}

/// Seal `entries` (zstd, then [`jkbase_seal`]) under `(key, id)` into a 0600 temp file in
/// `work`. What [`crate::Sender::send_part_list`] uploads.
pub(crate) fn seal_local(
    key: &ObjectKey,
    id: &ObjectId,
    entries: Vec<FileRef>,
    work: &Path,
) -> Result<(TempFile, Sealed)> {
    seal_reader(key, id, Encoding::Zstd, Lines::new(entries)?, work)
}

/// Check a downloaded list against its record entry `f` (which must be a
/// [`FileRole::PartList`]), open it and parse it. Nothing is written to disk.
pub fn open(f: &FileRef, sealed: &Path) -> Result<Vec<FileRef>> {
    if f.role != FileRole::PartList {
        return Err(bad("the record doesn't name this file as a part list"));
    }
    let mut p = Parser::new();
    let opened = open_into(f, sealed, &mut p).map(drop);
    if let Err(e) = opened {
        return Err(p.refusal().unwrap_or(e));
    }
    p.finish()
}

/// Download, check and open one part list a record names (the sealed bytes go to a scratch
/// directory in `work_dir`, removed after).
pub async fn fetch_part_list(s3: &S3Client, f: &FileRef, work_dir: &Path) -> Result<Vec<FileRef>> {
    let scratch = scratch::temp(|| tempfile::TempDir::new_in(work_dir))?;
    let sealed = scratch.path().join("sealed");
    s3.get_to_file(&names::object(&f.id), &f.version_id, &sealed, f.sealed_size)
        .await?;
    let f = f.clone();
    blocking(move || {
        let entries = open(&f, &sealed);
        drop(scratch);
        entries
    })
    .await
}

#[cfg(test)]
#[path = "part_list_tests.rs"]
mod tests;
