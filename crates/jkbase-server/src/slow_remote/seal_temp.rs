//! Seal a local segment into a temp file for upload. The engine hands the segment over as a
//! pinned byte stream (`ObjectStore::move_source`), so an overwrite can't delete it mid-copy.
//! It is sealed on a blocking thread at idle disk priority ([`IdleIo`]).
//!
//! The temp file is created new (`O_EXCL`) with mode 0600, under a name no other call uses, and
//! removed however the move ends ([`SealedTemp`]'s drop). One left by a crash is swept when the
//! work dir is next prepared (`config::prepare_work_dir`).

use super::config::TEMP_PREFIX;
use super::idle_io::IdleIo;
use anyhow::{Context, Result, bail};
use jkbase_objectstore::segments::ByteStream;
use jkbase_seal::{Encoding, ObjectId, ObjectKey, SealedInfo};
use std::io::{BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use tokio_util::io::{StreamReader, SyncIoBridge};

/// A sealed copy on disk, removed when dropped.
pub(crate) struct SealedTemp {
    path: PathBuf,
    pub(crate) info: SealedInfo,
}

impl SealedTemp {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SealedTemp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Removes a half-written temp file if sealing fails or is cancelled.
struct Partial(Option<PathBuf>);

impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Seal everything `src` yields (exactly `expect` plaintext bytes) under `(key, id)` into a new
/// temp file in `work_dir`. A source shorter or longer than `expect` is an error: the segment
/// changed or was reclaimed, and the copy would not match the size the index records.
pub(crate) async fn seal_stream(
    src: ByteStream,
    key: ObjectKey,
    id: ObjectId,
    expect: u64,
    work_dir: &Path,
) -> Result<SealedTemp> {
    let path = work_dir.join(format!("{TEMP_PREFIX}{}", id.to_hex()));
    let mut partial = Partial(Some(path.clone()));
    let p = path.clone();
    let info = tokio::task::spawn_blocking(move || -> Result<SealedInfo> {
        let _idle = IdleIo::enter();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&p)
            .with_context(|| format!("creating {}", p.display()))?;
        let reader = SyncIoBridge::new(StreamReader::new(src));
        let mut w = BufWriter::with_capacity(1 << 20, file);
        let info = jkbase_seal::seal(&key, &id, Encoding::None, reader, &mut w)?;
        w.flush()?;
        Ok(info)
    })
    .await
    .context("seal task")??;
    if info.plain_len != expect {
        bail!(
            "segment yielded {} bytes, the index records {expect}",
            info.plain_len
        );
    }
    partial.0 = None;
    Ok(SealedTemp { path, info })
}
