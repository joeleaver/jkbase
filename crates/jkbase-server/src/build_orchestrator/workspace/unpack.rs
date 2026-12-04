//! Streaming, charged `.tar.gz` unpack into a job's trees (the uploaded source, and a built
//! site's tarball, fresh or replayed from the build cache), and the [`survey`] that reads an
//! upload in memory, writing nothing, to size the job's one disk admission before it unpacks.
//!
//! A gzip expands without bound (about 1000:1 for zeros), so neither the archive's size nor a
//! fixed budget bounds what it writes; the charger does. Each entry is charged BEFORE it is
//! written: a file its data in whole blocks (tar-rs writes at most the header's size; holes in
//! a sparse file allocate nothing), any other entry a block, and a block for each parent
//! directory the entry may implicitly create. Past the charger's limit the unpack stops with
//! nothing more written. Directories are created last, deepest first, as
//! `tar::Archive::unpack` does, so a read-only directory can't block its own contents.
//!
//! **Parents** are counted against the previous entry's directories (its parents, and itself if
//! it is one), not the filesystem: a parent on that chain was charged at an earlier entry (by
//! induction), and any other is charged again. So every directory the unpack creates is
//! charged at least once, an archive in tree order (as archivers write them) is charged each
//! directory about once, and the total depends on the archive alone: the [`survey`] of an
//! upload computes exactly what its unpack will charge, in O(depth) memory.
//!
//! What is charged must be exactly what tar-rs may create, so entries are refused, not
//! skipped or reinterpreted, unless they are plain:
//! - **Paths:** relative names only (a leading `./` aside), at most [`MAX_DEPTH`] deep. tar-rs
//!   strips a leading `/` and creates every parent under `dest`; an absolute `/x/a/…/f` would
//!   otherwise make directories nobody charged. A `..` tar-rs would skip; refusing it says why.
//! - **Types:** files, directories, symlinks and hard links. A pax global header (`git archive`
//!   writes one) is skipped: tar-rs passes it through and it describes no file. tar-rs consumes
//!   pax and GNU long-name records itself when their header is ustar or GNU; one that reaches
//!   us came on an old v7 header that tar-rs did NOT apply, so the entry after it isn't named
//!   what its archiver meant, and the archive is refused. Any other type (a device, a FIFO, an
//!   unknown one) tar-rs writes as a regular file of the header's size; refused.
//! - **Count:** at most [`MAX_ENTRIES`] per archive. An inode is not a byte: ext4 makes one per
//!   16 KiB by default, so an archive of empty files could take four times its bytes' share of
//!   the host's inodes. Per HOST, inodes are bounded only through bytes: every entry is
//!   charged at least a block, so what the admitted jobs create is at most their reservations
//!   / 4 KiB inodes; the floor's share of inodes must cover that excess (design §6.4).
//!
//! Links write nothing outside: tar-rs canonicalizes every parent (and a hard link's source)
//! and refuses one outside `dest` before creating it, and never writes through a symlink (a
//! file replacing one unlinks it first). A symlink is created, not followed; a hard link adds
//! one directory entry to a file the job already holds.

use super::{BLOCK, Charge, dirent_cost, file_cost};
use crate::build_disk_budget::gib;
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use tar::EntryType;

/// Most path components one entry may have: real trees (a deep `node_modules`) stay far below.
pub(crate) const MAX_DEPTH: usize = 128;

/// Most entries one archive may hold (module docs).
pub(crate) const MAX_ENTRIES: u64 = 1_000_000;

/// The largest `jkbase.toml` a survey reads (real ones are a few KiB).
pub(crate) const MAX_MANIFEST_BYTES: u64 = 1 << 20;

/// The manifest's name at the root of an upload.
const MANIFEST: &str = "jkbase.toml";

/// What one plain entry is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Symlink,
    HardLink,
}

/// One entry, planned: its path under `dest`, kind, and charge (own + new parents).
struct Planned {
    rel: PathBuf,
    kind: Kind,
    /// Its own cost: a file's data blocks, a block for anything else.
    own: u64,
    /// Parents not on the previous entry's chain (module docs).
    parents: u64,
}

impl Planned {
    fn charge(&self) -> u64 {
        self.own.saturating_add(self.parents.saturating_mul(BLOCK))
    }
}

/// Plans every entry of an archive in order (module docs): the shared rules of [`survey`] and
/// [`unpack_tar_gz`], so the survey's total is exactly what the unpack charges.
struct Planner<'a> {
    what: &'a str,
    count: u64,
    /// The previous entry's directories, as path components from `dest`.
    chain: Vec<OsString>,
}

impl<'a> Planner<'a> {
    fn new(what: &'a str) -> Self {
        Self {
            what,
            count: 0,
            chain: Vec::new(),
        }
    }

    /// Plan `entry`, or `None` for one that writes nothing (a pax global header, or `.`).
    fn plan<R: Read>(&mut self, entry: &tar::Entry<'_, R>) -> Result<Option<Planned>> {
        let what = self.what;
        self.count += 1;
        if self.count > MAX_ENTRIES {
            bail!("{what} holds more than {MAX_ENTRIES} entries; refusing it");
        }
        let ty = entry.header().entry_type();
        let name = || String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let (kind, own) = match ty {
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                (Kind::File, file_cost(entry.size()))
            }
            EntryType::Directory => (Kind::Dir, BLOCK),
            EntryType::Symlink => (Kind::Symlink, BLOCK),
            EntryType::Link => (Kind::HardLink, BLOCK),
            EntryType::XGlobalHeader => return Ok(None),
            EntryType::XHeader | EntryType::GNULongName | EntryType::GNULongLink => bail!(
                "{what}: entry {} is a {ty:?} record on an old-style header, which the archive \
                 reader does not apply; refusing the archive",
                name()
            ),
            other => bail!(
                "{what}: entry {} is a {other:?}; only files, directories and links may be \
                 unpacked",
                name()
            ),
        };
        let Some(rel) = plain_path(&entry.path().context("a tar entry's path")?, what)? else {
            // Only `.`: the destination itself, which tar-rs leaves alone.
            return Ok(None);
        };
        let comps: Vec<OsString> = rel.iter().map(|c| c.to_os_string()).collect();
        let parent_comps = &comps[..comps.len() - 1];
        let shared = parent_comps
            .iter()
            .zip(&self.chain)
            .take_while(|(a, b)| a == b)
            .count();
        let parents = (parent_comps.len() - shared) as u64;
        self.chain = if kind == Kind::Dir {
            comps
        } else {
            parent_comps.to_vec()
        };
        Ok(Some(Planned {
            rel,
            kind,
            own,
            parents,
        }))
    }
}

/// What an upload will cost the host, read in memory without writing anything ([`survey`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Survey {
    /// What [`unpack_tar_gz`] will charge for it: exactly.
    pub unpack: u64,
    /// The most one link pass over (any subtree of) the unpacked tree charges
    /// (`ops::link_tree`, `build_cache::materialize_input`): a block per directory, implicit
    /// parent and symlink, and a directory entry per file name.
    pub link: u64,
    /// An upper bound of what `du` counts for any subtree's files hard-linked into a new tree
    /// (the source image is sized from it): every file's data blocks, plus one block of extent
    /// tree per started 128 MiB (ext4's longest extent; a file fragmented further can exceed
    /// it, and its target is then refused, never under-reserved), plus twice the link pass (a
    /// split ext4 directory's leaf blocks are at least half full).
    pub content: u64,
    /// The archive's root `jkbase.toml`, when it holds one (the last such entry wins, as in the
    /// unpack).
    pub manifest: Option<Vec<u8>>,
}

/// Survey the gzipped tar `reader` as [`unpack_tar_gz`] would unpack it, writing nothing:
/// refused as the unpack would be, and as soon as its unpack charge passes `limit`. Reads the
/// root `jkbase.toml`, which must be a regular file of at most [`MAX_MANIFEST_BYTES`].
pub(crate) fn survey(reader: impl Read, limit: u64, what: &str) -> Result<Survey> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(reader));
    let mut planner = Planner::new(what);
    let mut s = Survey::default();
    let mut data = 0u64;
    for entry in archive.entries().context("read the tar stream")? {
        let mut entry = entry.context("read a tar entry")?;
        let Some(p) = planner.plan(&entry)? else {
            continue;
        };
        s.unpack = s.unpack.saturating_add(p.charge());
        if s.unpack > limit {
            bail!(
                "{what} unpacks to more than {} (the project's storage quota); refusing it",
                gib(limit)
            );
        }
        let blocks = p.parents + u64::from(matches!(p.kind, Kind::Dir | Kind::Symlink));
        let names = match p.kind {
            Kind::File | Kind::HardLink => {
                dirent_cost(p.rel.file_name().expect("a plain path has a name"))
            }
            Kind::Dir | Kind::Symlink => 0,
        };
        s.link = s.link.saturating_add(blocks * BLOCK + names);
        if p.kind == Kind::File {
            let extents = entry.size().div_ceil(128 << 20).max(1);
            data = data.saturating_add(file_cost(entry.size()) + extents * BLOCK);
        }
        if p.rel == Path::new(MANIFEST) {
            s.manifest = match p.kind {
                Kind::File => Some(read_manifest(&mut entry, what)?),
                _ => bail!("{what}: its {MANIFEST} must be a regular file"),
            };
        }
    }
    s.content = data.saturating_add(s.link.saturating_mul(2));
    Ok(s)
}

/// The manifest entry's bytes, at most [`MAX_MANIFEST_BYTES`].
fn read_manifest(entry: &mut impl Read, what: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    entry
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {what}'s {MANIFEST}"))?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        bail!("{what}: its {MANIFEST} is larger than {MAX_MANIFEST_BYTES} bytes");
    }
    Ok(bytes)
}

/// Unpack the gzipped tar `reader` into `dest` (an existing directory in the job's trees),
/// every entry charged to `c` before it is written (module docs).
pub(crate) fn unpack_tar_gz(
    c: &mut impl Charge,
    reader: impl Read,
    dest: &Path,
    what: &str,
) -> Result<()> {
    c.job().owns(dest)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(reader));
    let mut planner = Planner::new(what);
    let mut dirs = Vec::new();
    for entry in archive.entries().context("read the tar stream")? {
        let mut entry = entry.context("read a tar entry")?;
        let Some(p) = planner.plan(&entry)? else {
            continue;
        };
        c.charge(p.charge(), what)?;
        if p.kind == Kind::Dir {
            dirs.push(entry);
        } else {
            entry
                .unpack_in(dest)
                .with_context(|| format!("unpack {}", p.rel.display()))?;
        }
    }
    dirs.sort_by(|a, b| b.path_bytes().cmp(&a.path_bytes()));
    for mut dir in dirs {
        dir.unpack_in(dest).context("unpack a directory")?;
    }
    Ok(())
}

/// `path` as the plain names tar-rs will create under the destination, or `None` for the
/// destination itself; refused if any component is anything but a name or `.` (an absolute
/// path, a `..`), or if it is more than [`MAX_DEPTH`] deep.
fn plain_path(path: &Path, what: &str) -> Result<Option<PathBuf>> {
    let mut rel = PathBuf::new();
    let mut depth = 0;
    for comp in path.components() {
        match comp {
            Component::Normal(name) => {
                depth += 1;
                if depth > MAX_DEPTH {
                    bail!(
                        "{what}: entry {} is more than {MAX_DEPTH} directories deep",
                        path.display()
                    );
                }
                rel.push(name);
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => bail!(
                "{what}: entry {} is not a relative path inside the archive (absolute, or with \
                 `..`); refusing it",
                path.display()
            ),
        }
    }
    Ok((depth > 0).then_some(rel))
}

#[cfg(test)]
mod tests;
