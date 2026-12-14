//! Content-derived source mtimes for cargo's freshness check (design §4.2).
//!
//! Cargo calls a path package's unit fresh when no source file is newer than the unit's dep-info.
//! The workspace is a fresh copy every build (`std::fs::copy`: every mtime is "now"), so without
//! this every workspace crate would rebuild — correct, but slow. Keeping the UPLOAD's mtimes would
//! be wrong: an older tree redeployed, or one from a machine whose clock is behind, could carry a
//! changed file with an mtime older than the cached output, and cargo would call it fresh.
//!
//! So mtimes come from content. A manifest on the compile cache maps each workspace path to
//! `(sha256, assigned mtime)`. A file whose hash matches keeps its recorded mtime; a new or changed
//! one gets `T`, the build's start, which is later than every output of an earlier build. A
//! directory is treated the same over its sorted entry names (`rerun-if-changed=<dir>` scans
//! directory mtimes, which is how a deletion shows).
//!
//! **Clock:** `T = max(now, high_water + 1 s)`, `high_water` being the latest time any earlier
//! build recorded at its end. A guest clock that steps backwards then causes extra rebuilds, never
//! a missed one. The manifest is tenant-writable (COMPILE runs the tenant's code as root): a
//! tampered one can only make that tenant's own build wrong, which its source can anyway.
//!
//! A file's hash covers its mode bits as well as its bytes. Symlinks keep whatever mtime the copy
//! gave them, but their targets are recorded: a link added, removed or retargeted can change what
//! a path resolves to with no file's content changing (cargo follows links), so when any link
//! changed every path gets `T` — a full rebuild of the workspace crates, never a missed one.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Manifest format tag (first line). Anything else reads as an empty manifest.
const HEADER: &str = "jkbuild-mtimes-v1";
/// Larger than any real manifest; a bigger file is ignored (an empty manifest: all rebuild).
const MAX_MANIFEST_BYTES: u64 = 64 << 20;
/// Nanoseconds in a second.
const SEC: i128 = 1_000_000_000;

/// Unix time in nanoseconds.
pub type Nanos = i128;

/// What a manifest path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A symlink: its hash is over its target; its mtime is not managed (recorded as 0).
    Link,
}

impl Kind {
    fn tag(self) -> char {
        match self {
            Kind::File => 'f',
            Kind::Dir => 'd',
            Kind::Link => 'l',
        }
    }

    fn from_tag(t: &str) -> Option<Self> {
        Some(match t {
            "f" => Kind::File,
            "d" => Kind::Dir,
            "l" => Kind::Link,
            _ => return None,
        })
    }
}

/// What the manifest records per workspace path (relative, raw bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub hash: [u8; 32],
    pub mtime: Nanos,
}

/// The parsed manifest.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The latest time an earlier build recorded at its end.
    pub high_water: Nanos,
    pub entries: HashMap<Vec<u8>, Entry>,
}

impl Manifest {
    /// Parse `bytes`; `None` when malformed (the caller then treats the cache's `target/` as built
    /// against unknown mtimes).
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines();
        if lines.next()? != HEADER {
            return None;
        }
        let high_water = lines.next()?.strip_prefix("hw ")?.parse().ok()?;
        let mut entries = HashMap::new();
        for line in lines {
            let mut f = line.split(' ');
            let (kind, hash, mtime, path) = (f.next()?, f.next()?, f.next()?, f.next()?);
            if f.next().is_some() {
                return None;
            }
            let entry = Entry {
                kind: Kind::from_tag(kind)?,
                hash: unhex(hash)?.try_into().ok()?,
                mtime: mtime.parse().ok()?,
            };
            if entries.insert(unhex(path)?, entry).is_some() {
                return None;
            }
        }
        Some(Self {
            high_water,
            entries,
        })
    }

    /// Serialize, with `high_water` as given.
    pub fn render(&self) -> String {
        let mut keys: Vec<&Vec<u8>> = self.entries.keys().collect();
        keys.sort();
        let mut out = format!("{HEADER}\nhw {}\n", self.high_water);
        for k in keys {
            let e = &self.entries[k];
            out.push_str(&format!("{} {} {} {}\n", e.kind.tag(), hex(&e.hash), e.mtime, hex(k)));
        }
        out
    }
}

/// `T` for a build starting at `now` after builds that recorded `high_water` (module docs).
pub fn build_time(now: Nanos, high_water: Nanos) -> Nanos {
    now.max(high_water.saturating_add(SEC))
}

/// The mtime a file or directory gets: its recorded one when its kind and content hash are
/// unchanged (and the record isn't later than `t`), else `t`.
pub fn assign(previous: Option<&Entry>, kind: Kind, hash: &[u8; 32], t: Nanos) -> Entry {
    match previous {
        Some(e) if e.kind == kind && &e.hash == hash && e.mtime <= t => *e,
        _ => Entry {
            kind,
            hash: *hash,
            mtime: t,
        },
    }
}

/// Assign every file and directory under `root` its content-derived mtime (module docs) and
/// return the new manifest (all current paths; `high_water` = `t`, to be raised at the end of the
/// build by the caller). Errors on unreadable entries: the caller then builds without the compile
/// cache.
pub fn normalize(root: &Path, previous: &Manifest, t: Nanos) -> io::Result<Manifest> {
    // Hash everything first (post-order, so a directory follows its contents), then decide.
    let mut found: Vec<(Vec<u8>, Kind, [u8; 32])> = Vec::new();
    walk(root, root, &mut found)?;
    let links = |entries: &mut dyn Iterator<Item = (&Vec<u8>, Kind, &[u8; 32])>| {
        let mut v: Vec<(Vec<u8>, [u8; 32])> = entries
            .filter(|(_, k, _)| *k == Kind::Link)
            .map(|(p, _, h)| (p.clone(), *h))
            .collect();
        v.sort();
        v
    };
    let links_changed = links(&mut found.iter().map(|(p, k, h)| (p, *k, h)))
        != links(&mut previous.entries.iter().map(|(p, e)| (p, e.kind, &e.hash)));
    let mut next = Manifest {
        high_water: t,
        entries: HashMap::with_capacity(found.len()),
    };
    for (rel, kind, hash) in found {
        let entry = if kind == Kind::Link {
            Entry { kind, hash, mtime: 0 }
        } else {
            let prev = if links_changed { None } else { previous.entries.get(&rel) };
            let e = assign(prev, kind, &hash, t);
            set_mtime(&root.join(OsStr::from_bytes(&rel)), e.mtime)?;
            e
        };
        next.entries.insert(rel, entry);
    }
    Ok(next)
}

/// Post-order walk of `dir`, pushing `(relative path, kind, hash)` for everything under it and
/// then `dir` itself (the root as key "": a package at the workspace root may
/// `rerun-if-changed=.`). A directory's hash is over its sorted (kind, name) entries.
fn walk(root: &Path, dir: &Path, found: &mut Vec<(Vec<u8>, Kind, [u8; 32])>) -> io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    let mut h = Sha256::new();
    h.update(b"dir\0");
    for entry in entries {
        let path = entry.path();
        let ft = entry.file_type()?;
        let tag = if ft.is_dir() {
            walk(root, &path, found)?;
            b'd'
        } else if ft.is_file() {
            found.push((rel(root, &path)?, Kind::File, file_hash(&path)?));
            b'f'
        } else if ft.is_symlink() {
            found.push((rel(root, &path)?, Kind::Link, link_hash(&path)?));
            b'l'
        } else {
            b'o'
        };
        let name = entry.file_name();
        h.update([tag]);
        h.update((name.len() as u64).to_le_bytes());
        h.update(name.as_bytes());
    }
    found.push((rel(root, dir)?, Kind::Dir, h.finalize().into()));
    Ok(())
}

fn rel(root: &Path, path: &Path) -> io::Result<Vec<u8>> {
    Ok(path
        .strip_prefix(root)
        .map_err(io::Error::other)?
        .as_os_str()
        .as_bytes()
        .to_vec())
}

/// sha256 of a symlink's target string.
fn link_hash(path: &Path) -> io::Result<[u8; 32]> {
    let mut h = Sha256::new();
    h.update(b"link\0");
    h.update(std::fs::read_link(path)?.as_os_str().as_bytes());
    Ok(h.finalize().into())
}

/// sha256 of a regular file's mode bits and bytes, tagged so a file and a directory never share
/// a hash.
fn file_hash(path: &Path) -> io::Result<[u8; 32]> {
    use std::os::unix::fs::PermissionsExt;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    h.update(b"file\0");
    h.update((f.metadata()?.permissions().mode() & 0o7777).to_le_bytes());
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

/// Set `path`'s atime and mtime to `t` (never following a symlink).
pub fn set_mtime(path: &Path, t: Nanos) -> io::Result<()> {
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let ts = libc::timespec {
        tv_sec: t.div_euclid(SEC) as libc::time_t,
        tv_nsec: t.rem_euclid(SEC) as libc::c_long,
    };
    let times = [ts, ts];
    // SAFETY: valid NUL-terminated path and a two-element timespec array.
    let r = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Unix time now, in nanoseconds (0 if the clock reads before the epoch).
pub fn now() -> Nanos {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as Nanos)
        .unwrap_or(0)
}

/// Read the manifest at `path`; `None` when absent, not a regular file, too large, unreadable or
/// malformed.
pub fn load(path: &Path) -> Option<Manifest> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && m.len() <= MAX_MANIFEST_BYTES => {
            Manifest::parse(&std::fs::read(path).ok()?)
        }
        _ => None,
    }
}

/// Write `manifest` to `path` durably: temp, fsync, rename, fsync of the directory.
pub fn store(path: &Path, manifest: &Manifest) -> io::Result<()> {
    use std::io::Write;
    let mut tmp: PathBuf = path.to_path_buf();
    tmp.set_file_name(format!(
        "{}.tmp",
        path.file_name().unwrap_or(OsStr::new("mtimes")).to_string_lossy()
    ));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(manifest.render().as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
#[path = "mtimes_tests.rs"]
mod tests;
