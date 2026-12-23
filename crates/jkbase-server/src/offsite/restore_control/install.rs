//! Putting the staged control store in place, whole or not at all.
//!
//! - **Nothing to replace:** the staged file is linked at the live name, which fails if anything
//!   appeared there meanwhile.
//! - **A store to replace:** it first gets a second name, then the staged one is renamed over the
//!   live name. A crash leaves the old store live or the new one, and the old one kept
//!   (P0-RSTC-2).
//! - The lock redb takes on its file is held on the old one throughout, so no server has it open,
//!   and none can open it before the new one is in its place.

use super::super::restore::install::{remove_file, sync_dir};
use super::ending::Live;
use anyhow::{Context, Result, bail, ensure};
use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Seek};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The server's control store, in its data dir.
pub(super) const LIVE: &str = "jkbase.redb";
/// A store that was replaced: this and when.
pub(super) const REPLACED: &str = "jkbase.redb.replaced-";

/// The control store there is, locked as a running server would.
#[derive(Debug)]
pub(super) struct Existing {
    locked: File,
}

impl Existing {
    pub(super) fn len(&self) -> Result<u64> {
        Ok(self.locked.metadata()?.len())
    }

    /// Its bytes, to a new file only we can read. By the descriptor the lock is on.
    pub(super) fn copy_to(&self, path: &Path) -> Result<()> {
        let mut to = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        let mut from = &self.locked;
        from.rewind()?;
        std::io::copy(&mut from, &mut to).context("copying the control store that is here")?;
        Ok(())
    }
}

/// `f`'s lock, or `busy` if somebody has it.
pub(super) fn lock(f: File, busy: &str) -> Result<File> {
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(TryLockError::WouldBlock) => bail!("{busy}"),
        Err(TryLockError::Error(e)) => Err(e).context("locking"),
    }
}

/// Whether there is a control store in `data_dir`, whatever it is.
pub(super) fn there(data_dir: &Path) -> Result<Live> {
    let live = data_dir.join(LIVE);
    match live.symlink_metadata() {
        Ok(_) => Ok(Live::Old),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Live::Nothing),
        Err(e) => Err(e).with_context(|| live.display().to_string()),
    }
}

/// Lock the control store in `data_dir`, if there is one; without `replace`, refuse one. Its
/// content isn't looked at: a damaged one may be why it is replaced.
pub(super) fn existing(data_dir: &Path, replace: bool) -> Result<Option<Existing>> {
    let live = data_dir.join(LIVE);
    let meta = match live.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        m => m.with_context(|| live.display().to_string())?,
    };
    ensure!(
        replace,
        "there is a control store at {}: this is for a machine that lost its own. \
         Add --replace to put the copy in its place (the one there is kept)",
        live.display()
    );
    ensure!(
        meta.file_type().is_file(),
        "{} is not a regular file",
        live.display()
    );
    let f = File::open(&live).with_context(|| live.display().to_string())?;
    let busy = format!(
        "{} is in use: is jkbase-server still running? Stop it first",
        live.display()
    );
    let locked = lock(f, &busy)?;
    Ok(Some(Existing { locked }))
}

/// A name for the replaced store that nothing has.
fn aside(data_dir: &Path, now: u64) -> Result<PathBuf> {
    for n in 0..1000 {
        let p = data_dir.join(format!("{REPLACED}{now}-{n}"));
        if p.symlink_metadata().is_err() {
            return Ok(p);
        }
    }
    bail!("too many replaced control stores in {}", data_dir.display())
}

/// Keep the live store under a second name, not yet durable. Returns it.
pub(super) fn keep(data_dir: &Path, _lock: &Existing, now: u64) -> Result<PathBuf> {
    let kept = aside(data_dir, now)?;
    std::fs::hard_link(data_dir.join(LIVE), &kept)
        .with_context(|| format!("keeping the old control store as {}", kept.display()))?;
    Ok(kept)
}

/// Every store kept by [`keep`], in this run or another.
pub(super) fn all_kept(data_dir: &Path) -> Result<Vec<PathBuf>> {
    super::disk::named(data_dir, REPLACED)
}

/// Take [`keep`] back: `kept` is still another name of the live store.
pub(super) fn unkeep(data_dir: &Path, kept: &Path) -> Result<()> {
    let id = |p: &Path| p.symlink_metadata().map(|m| (m.dev(), m.ino()));
    ensure!(
        id(kept)? == id(&data_dir.join(LIVE))?,
        "{} is not the live control store",
        kept.display()
    );
    remove_file(kept)?;
    sync_dir(data_dir)
}

/// Make `staged`, closed, the live store; `replacing`: over the one locked and kept. An error
/// means that it isn't. [`settle`] comes next.
pub(super) fn install(data_dir: &Path, staged: &Path, replacing: bool) -> Result<()> {
    File::open(staged)?.sync_all()?;
    let live = data_dir.join(LIVE);
    if replacing {
        std::fs::rename(staged, &live)?;
    } else {
        std::fs::hard_link(staged, &live).with_context(|| {
            format!(
                "putting the control store at {} (was jkbase-server started meanwhile?)",
                live.display()
            )
        })?;
    }
    Ok(())
}

/// After [`install`]: the live name is its only one, durably.
pub(super) fn settle(data_dir: &Path, staged: &Path) -> Result<()> {
    remove_file(staged)?;
    sync_dir(data_dir)
}
