//! Streaming, charged `.tar.gz` unpack into a job's trees: the uploaded source and a built
//! site's tarball (fresh, or replayed from the build cache).
//!
//! A gzip expands without bound (about 1000:1 for zeros), so neither the archive's size nor a
//! fixed budget bounds what it writes; the charger does. Each entry is charged BEFORE it is
//! written: a file its data in whole blocks (tar-rs writes at most the header's size; holes in
//! a sparse file allocate nothing), any other entry a block, and every parent directory the
//! entry would implicitly create a block each. Past the charger's limit the unpack stops with
//! nothing more written. Directories are created last, deepest first, as
//! `tar::Archive::unpack` does, so a read-only directory can't block its own contents. tar-rs
//! refuses entries that escape the destination (`..`, absolute paths, writes through links).

use super::{BLOCK, Charge, file_cost};
use anyhow::{Context, Result};
use std::path::{Component, Path};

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
    for entry in archive.entries().context("read the tar stream")? {
        let mut entry = entry.context("read a tar entry")?;
        let ty = entry.header().entry_type();
        let own = if ty.is_file() || ty.is_contiguous() || ty.is_gnu_sparse() {
            file_cost(entry.size())
        } else {
            BLOCK
        };
        let rel = entry.path().context("a tar entry's path")?.into_owned();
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

/// How many of `rel`'s parent directories don't exist under `dest` yet: unpacking an entry
/// creates them. Only plain names count (an entry tar-rs would refuse writes nothing).
fn missing_parents(dest: &Path, rel: &Path) -> u64 {
    let mut at = dest.to_path_buf();
    let mut missing = 0;
    let comps: Vec<_> = rel.components().collect();
    for comp in comps.iter().take(comps.len().saturating_sub(1)) {
        match comp {
            Component::Normal(name) => {
                at.push(name);
                if missing > 0 || std::fs::symlink_metadata(&at).is_err() {
                    missing += 1;
                }
            }
            Component::CurDir => {}
            _ => return 0,
        }
    }
    missing
}
