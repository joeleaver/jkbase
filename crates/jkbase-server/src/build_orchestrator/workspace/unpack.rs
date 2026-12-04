//! Streaming, charged `.tar.gz` unpack into a job's trees: the uploaded source and a built
//! site's tarball (fresh, or replayed from the build cache).
//!
//! A gzip expands without bound (about 1000:1 for zeros), so neither the archive's size nor a
//! fixed budget bounds what it writes; the charger does. Each entry is charged BEFORE it is
//! written: a file its data in whole blocks (tar-rs writes at most the header's size; holes in
//! a sparse file allocate nothing), any other entry a block, and every parent directory the
//! entry would implicitly create a block each. Past the charger's limit the unpack stops with
//! nothing more written. Directories are created last, deepest first, as
//! `tar::Archive::unpack` does, so a read-only directory can't block its own contents.
//!
//! What is charged must be exactly what tar-rs may create, so entries are refused, not
//! skipped or reinterpreted, unless they are plain:
//! - **Paths:** relative names only (a leading `./` aside), at most [`MAX_DEPTH`] deep. tar-rs
//!   strips a leading `/` and creates every parent under `dest`; an absolute `/x/a/…/f` would
//!   otherwise make thousands of directories the parent count (which stops at the root) never
//!   saw. A `..` tar-rs would skip; refusing it says why.
//! - **Types:** files, directories, symlinks and hard links (plus the pax and GNU metadata
//!   records tar-rs reads for the next entry, which write nothing). tar-rs writes any other
//!   type, a device, a FIFO or an unknown one, as a regular file of the header's size.
//! - **Count:** at most [`MAX_ENTRIES`]. Each costs at least a block, but an inode is not a
//!   byte: ext4 makes one per 16 KiB by default, so an archive of empty files at the job's
//!   limit could take four times its share of the host's inodes.
//!
//! Links write nothing outside: tar-rs canonicalizes every parent (and a hard link's source)
//! and refuses one outside `dest` before creating it, and never writes through a symlink (a
//! file replacing one unlinks it first). A symlink is created, not followed; a hard link adds
//! one directory entry to a file the job already holds.

use super::{BLOCK, Charge, file_cost};
use anyhow::{Context, Result, bail};
use std::path::{Component, Path, PathBuf};
use tar::EntryType;

/// Most path components one entry may have: real trees (a deep `node_modules`) stay far below.
pub(crate) const MAX_DEPTH: usize = 128;

/// Most entries one archive may hold (module docs).
pub(crate) const MAX_ENTRIES: u64 = 1_000_000;

/// Unpack the gzipped tar `reader` into `dest` (an existing directory in the job's trees),
/// every entry charged to `c` before it is written (module docs).
pub(crate) fn unpack_tar_gz(
    c: &mut impl Charge,
    reader: impl std::io::Read,
    dest: &Path,
    what: &str,
) -> Result<()> {
    c.job().owns(dest)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(reader));
    let mut dirs = Vec::new();
    let mut count = 0u64;
    for entry in archive.entries().context("read the tar stream")? {
        let mut entry = entry.context("read a tar entry")?;
        count += 1;
        if count > MAX_ENTRIES {
            bail!("{what} holds more than {MAX_ENTRIES} entries; refusing it");
        }
        let ty = entry.header().entry_type();
        let own = match ty {
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                file_cost(entry.size())
            }
            EntryType::Directory | EntryType::Symlink | EntryType::Link => BLOCK,
            EntryType::XHeader
            | EntryType::XGlobalHeader
            | EntryType::GNULongName
            | EntryType::GNULongLink => continue,
            other => bail!(
                "{what}: entry {} is a {other:?}; only files, directories and links may be \
                 unpacked",
                String::from_utf8_lossy(&entry.path_bytes())
            ),
        };
        let Some(rel) = plain_path(&entry.path().context("a tar entry's path")?, what)? else {
            // Only `.`: the destination itself, which tar-rs leaves alone.
            continue;
        };
        let parents = missing_parents(dest, &rel).saturating_mul(BLOCK);
        c.charge(own.saturating_add(parents), what)?;
        if ty.is_dir() {
            dirs.push(entry);
        } else {
            entry
                .unpack_in(dest)
                .with_context(|| format!("unpack {}", rel.display()))?;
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

/// How many of `rel`'s parent directories (plain names: [`plain_path`]) don't exist under
/// `dest` yet: unpacking an entry creates them, as tar-rs does, looking each up the same way.
fn missing_parents(dest: &Path, rel: &Path) -> u64 {
    let mut at = dest.to_path_buf();
    let mut missing = 0;
    let comps: Vec<_> = rel.components().collect();
    for comp in comps.iter().take(comps.len().saturating_sub(1)) {
        at.push(comp);
        if missing > 0 || std::fs::symlink_metadata(&at).is_err() {
            missing += 1;
        }
    }
    missing
}
