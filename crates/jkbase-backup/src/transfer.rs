//! Sending sealed files, records, retire notes and the control store to a provider, and
//! fetching them back (keeper checks, hand restores).
//!
//! **Order within one copy** (design, "What is backed up"): files first, then — after
//! [`Sender::check_present`] confirms the provider holds every file at the exact version a
//! record will name — the record, then the control store last. A copy without a record
//! doesn't exist, so a crash anywhere leaves at worst unnamed files the keeper deletes.

use crate::record::{self, CopyRecord, FileRef, FileRole, RetireNote};
use crate::{Error, Result, names};
use jkbase_s3::{PutResult, S3Client, StorageClass};
use jkbase_seal::{
    DataKey, Encoding, Identity, ObjectId, ObjectKey, Recipient, SealedInfo, envelope,
};
use sha2::{Digest, Sha256};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

/// zstd level for whole-file backups: database tars and indexes compress well at 3, and
/// higher levels cost CPU the host's tenants need more.
const ZSTD_LEVEL: i32 = 3;
/// `HEAD`s in flight while checking a record's files before it is written.
const PRESENCE_CHECKS: usize = 16;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Io(std::io::Error::other(format!("worker panicked: {e}"))))?
}

/// Writes one provider's copies. Holds only public keys: it can make records and envelopes
/// but never read them back.
pub struct Sender {
    s3: S3Client,
    /// The keeper's and the recovery key's public halves: every record, note and control
    /// store copy is readable by either.
    recipients: Vec<Recipient>,
    class: StorageClass,
    /// Where sealed temp files go (0600, removed after upload). Needs room for the largest
    /// single file sent.
    work_dir: PathBuf,
}

impl Sender {
    pub fn new(
        s3: S3Client,
        recipients: Vec<Recipient>,
        class: StorageClass,
        work_dir: PathBuf,
    ) -> Result<Self> {
        if recipients.is_empty() {
            return Err(Error::BadRecord(
                "a sender needs the keeper and recovery keys".into(),
            ));
        }
        Ok(Self {
            s3,
            recipients,
            class,
            work_dir,
        })
    }

    fn recipients(&self) -> Vec<&Recipient> {
        self.recipients.iter().collect()
    }

    /// Seal `src` under a fresh id with a key derived from `data_key`, compressing first if
    /// `encoding` is `Zstd`, and upload it. The returned [`FileRef`] is what a record names.
    pub async fn send_file(
        &self,
        data_key: &DataKey,
        src: &Path,
        encoding: Encoding,
        role: FileRole,
    ) -> Result<FileRef> {
        let id = ObjectId::random();
        let key = data_key.object_key(&id);
        let (src, work, k) = (src.to_path_buf(), self.work_dir.clone(), key.clone());
        let (tmp, info) = blocking(move || seal_local(&k, &id, encoding, &src, &work)).await?;
        let name = names::object(&id);
        let put = self.s3.put_file(&name, tmp.path(), self.class).await?;
        if put.size != info.sealed_len {
            return Err(Error::Mismatch {
                name,
                why: format!("sent {} bytes, provider took {}", info.sealed_len, put.size),
            });
        }
        Ok(FileRef {
            id,
            version_id: put.version_id,
            role,
            sealed_size: info.sealed_len,
            sealed_sha256: hex(&info.sealed_sha256),
            plain_size: info.plain_len,
            encoding,
            key,
        })
    }

    /// The files of `files` the provider doesn't hold at exactly the named version and size,
    /// checked by a `HEAD` of each named version (a few at a time) before a record is written:
    /// cost follows the record, not the bucket. Empty means the record may go.
    pub async fn check_present<'a>(&self, files: &'a [FileRef]) -> Result<Vec<&'a FileRef>> {
        use futures_util::{StreamExt, TryStreamExt};
        let found: Vec<(&FileRef, bool)> = futures_util::stream::iter(files)
            .map(|f| async move {
                let head = self
                    .s3
                    .head(&names::object(&f.id), Some(&f.version_id))
                    .await?;
                Ok::<_, Error>((f, head.is_some_and(|h| h.size == f.sealed_size)))
            })
            .buffer_unordered(PRESENCE_CHECKS)
            .try_collect()
            .await?;
        Ok(found
            .into_iter()
            .filter(|(_, ok)| !ok)
            .map(|(f, _)| f)
            .collect())
    }

    /// Write a copy record under a fresh name. Call only once [`Sender::check_present`] came
    /// back empty for its files.
    pub async fn send_record(&self, r: &CopyRecord) -> Result<(String, PutResult)> {
        let body = record::seal_record(&self.recipients(), r)?;
        let name = names::new_record();
        let put = self.s3.put_bytes(&name, body.into(), self.class).await?;
        Ok((name, put))
    }

    pub async fn send_retire_note(&self, n: &RetireNote) -> Result<(String, PutResult)> {
        let body = record::seal_retire_note(&self.recipients(), n)?;
        let name = names::new_retire_note();
        let put = self.s3.put_bytes(&name, body.into(), self.class).await?;
        Ok((name, put))
    }

    /// Send a control-store snapshot (a file the caller took consistently) as a new version of
    /// the fixed [`names::CONTROL_STORE`] name, age-encrypted to the keeper and recovery keys,
    /// zstd-compressed inside the envelope.
    pub async fn send_control_store(&self, snapshot: &Path) -> Result<PutResult> {
        let (src, work, recipients) = (
            snapshot.to_path_buf(),
            self.work_dir.clone(),
            self.recipients.clone(),
        );
        let tmp = blocking(move || {
            let refs: Vec<&Recipient> = recipients.iter().collect();
            seal_control_store_local(&refs, &src, &work)
        })
        .await?;
        Ok(self
            .s3
            .put_file(names::CONTROL_STORE, tmp.path(), self.class)
            .await?)
    }
}

/// Download one file of a record, check it is exactly what the record says (size, SHA-256),
/// open it with the record's key and, for `Zstd`, decompress it. The plaintext appears at
/// `dst` (mode 0600, never replacing a file) only once all of that passed.
pub async fn fetch_file(s3: &S3Client, f: &FileRef, work_dir: &Path, dst: &Path) -> Result<()> {
    let name = names::object(&f.id);
    let scratch = tempfile::TempDir::new_in(work_dir)?;
    let sealed = scratch.path().join("sealed");
    s3.get_to_file(&name, &f.version_id, &sealed, f.sealed_size)
        .await?;
    let (f, work, dst) = (f.clone(), work_dir.to_path_buf(), dst.to_path_buf());
    blocking(move || {
        open_local(&f, &sealed, &work, &dst)?;
        drop(scratch);
        Ok(())
    })
    .await
}

/// Download and open the control store's version `version_id` of `size` bytes (a hand
/// restore picks one by upload date from the listing, which gives both) with the recovery or
/// keeper identity, into `dst`.
pub async fn fetch_control_store(
    s3: &S3Client,
    version_id: &str,
    size: u64,
    identity: Identity,
    work_dir: &Path,
    dst: &Path,
) -> Result<()> {
    let scratch = tempfile::TempDir::new_in(work_dir)?;
    let sealed = scratch.path().join("sealed");
    s3.get_to_file(names::CONTROL_STORE, version_id, &sealed, size)
        .await?;
    let (work, dst) = (work_dir.to_path_buf(), dst.to_path_buf());
    blocking(move || {
        open_control_store_local(&identity, &sealed, &work, &dst)?;
        drop(scratch);
        Ok(())
    })
    .await
}

/// Fetch and open a record or retire note's raw envelope (bounded by
/// [`record::MAX_ENVELOPE`]).
pub async fn fetch_envelope(s3: &S3Client, name: &str, version_id: &str) -> Result<Vec<u8>> {
    Ok(s3
        .get_bytes(name, version_id, record::MAX_ENVELOPE)
        .await?
        .to_vec())
}

// The local halves of sending and fetching: no network, so they are tested on their own.

/// Seal (zstd first, for `Zstd`) `src` into a 0600 temp file in `work`.
pub(crate) fn seal_local(
    key: &ObjectKey,
    id: &ObjectId,
    encoding: Encoding,
    src: &Path,
    work: &Path,
) -> Result<(tempfile::NamedTempFile, SealedInfo)> {
    let mut tmp = tempfile::NamedTempFile::new_in(work)?;
    let input = BufReader::new(std::fs::File::open(src)?);
    let mut out = BufWriter::new(tmp.as_file_mut());
    let info = match encoding {
        Encoding::None => jkbase_seal::seal(key, id, encoding, input, &mut out)?,
        Encoding::Zstd => {
            let z = zstd::stream::read::Encoder::new(input, ZSTD_LEVEL)?;
            jkbase_seal::seal(key, id, encoding, z, &mut out)?
        }
    };
    out.flush()?;
    drop(out);
    Ok((tmp, info))
}

/// Check a downloaded file against its record (SHA-256), open it, decompress if `Zstd`, and
/// only then put the plaintext at `dst` (0600, never replacing a file).
pub(crate) fn open_local(f: &FileRef, sealed: &Path, work: &Path, dst: &Path) -> Result<()> {
    let mismatch = |why: &str| Error::Mismatch {
        name: names::object(&f.id),
        why: why.into(),
    };
    let mut h = Sha256::new();
    std::io::copy(&mut std::fs::File::open(sealed)?, &mut h)?;
    if hex(&h.finalize()) != f.sealed_sha256 {
        return Err(mismatch("sha256 differs from the record"));
    }
    let mut out = tempfile::NamedTempFile::new_in(work)?;
    let input = BufReader::new(std::fs::File::open(sealed)?);
    let (enc, inner) = match f.encoding {
        Encoding::None => {
            let mut w = BufWriter::new(out.as_file_mut());
            let r = jkbase_seal::open(&f.key, &f.id, input, &mut w)?;
            w.flush()?;
            r
        }
        Encoding::Zstd => {
            let mut w = zstd::stream::write::Decoder::new(BufWriter::new(out.as_file_mut()))?;
            let r = jkbase_seal::open(&f.key, &f.id, input, &mut w)?;
            w.flush()?;
            r
        }
    };
    if enc != f.encoding || inner != f.plain_size {
        return Err(mismatch("opened, but not as the record describes"));
    }
    out.as_file().sync_all()?;
    out.persist_noclobber(dst).map_err(|e| Error::Io(e.error))?;
    Ok(())
}

/// zstd, then an age envelope to `recipients`, into a 0600 temp file in `work`.
pub(crate) fn seal_control_store_local(
    recipients: &[&Recipient],
    src: &Path,
    work: &Path,
) -> Result<tempfile::NamedTempFile> {
    let mut tmp = tempfile::NamedTempFile::new_in(work)?;
    let z =
        zstd::stream::read::Encoder::new(BufReader::new(std::fs::File::open(src)?), ZSTD_LEVEL)?;
    let mut out = BufWriter::new(tmp.as_file_mut());
    envelope::seal_stream(recipients, z, &mut out)?;
    out.flush()?;
    drop(out);
    Ok(tmp)
}

pub(crate) fn open_control_store_local(
    identity: &Identity,
    sealed: &Path,
    work: &Path,
    dst: &Path,
) -> Result<()> {
    let mut out = tempfile::NamedTempFile::new_in(work)?;
    {
        let mut w = zstd::stream::write::Decoder::new(BufWriter::new(out.as_file_mut()))?;
        envelope::open_stream(identity, std::fs::File::open(sealed)?, &mut w)?;
        w.flush()?;
    }
    out.as_file().sync_all()?;
    out.persist_noclobber(dst).map_err(|e| Error::Io(e.error))?;
    Ok(())
}

#[cfg(test)]
#[path = "transfer_tests.rs"]
mod tests;
