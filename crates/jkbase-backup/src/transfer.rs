//! Sending sealed files, records, retire notes and the control store to a provider, and
//! fetching them back (keeper checks, hand restores).
//!
//! **Order within one copy** (design, "What is backed up"): files first, then — after
//! [`Sender::check_present`] confirms the provider holds every file at the exact version a
//! record will name — the record, then the control store last. A copy without a record
//! doesn't exist, so a crash anywhere leaves at worst unnamed files the keeper deletes.

use crate::digest_io::{CappedWriter, ExactReader, HashingReader};
use crate::record::{self, CopyRecord, FileRef, FileRole, RetireNote};
use crate::{Error, Result, names};
use jkbase_pace::ReadLimit;
use jkbase_pace::priority::DropAtNormal;
use jkbase_pace::scratch::{self, ScratchFile};
use jkbase_s3::{ObjectHead, PutResult, S3Client, StorageClass};
use jkbase_seal::{
    DataKey, Encoding, Identity, ObjectId, ObjectKey, Recipient, SealError, SealedInfo, envelope,
};
use sha2::{Digest, Sha256};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

/// zstd level for whole-file backups: database tars and indexes compress well at 3, and
/// higher levels cost CPU the host's tenants need more.
const ZSTD_LEVEL: i32 = 3;
/// Each write of a scratch file raises the thread and lowers it again: not for every few KB.
const WRITE_BUFFER: usize = 256 << 10;
/// `HEAD`s in flight while checking a record's files before it is written.
const PRESENCE_CHECKS: usize = 16;

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Worker(e.to_string()))?
}

/// Writes one bucket's copies. Holds only public keys: it can make records and envelopes but
/// never read them back. **One per bucket:** the nightly bucket (Infrequent Access, 30-day
/// lock) and the hourly one (Standard, 2-day lock, its own credentials) are two senders, each
/// with its own client and storage class, so nothing sent through one can land in the other.
pub struct Sender {
    pub(crate) s3: S3Client,
    /// The keeper's and the recovery key's public halves: every record, note and control
    /// store copy is readable by either.
    recipients: Vec<Recipient>,
    class: StorageClass,
    /// Where sealed temp files go (0600, removed after upload). One for each send
    /// under way, so sends side by side need room for all of theirs together.
    work_dir: PathBuf,
    /// What every read of the server's disk waits for, the client's reads included.
    limit: ReadLimit,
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
            limit: ReadLimit::none(),
        })
    }

    /// Read what is sent no faster than `limit`: the source as it is sealed, the sealed file each
    /// time the client reads it, and what is read again to check an upload. Waiting for it never
    /// outlives the call: dropping the future ends its reads.
    pub fn with_read_limit(mut self, limit: ReadLimit) -> Self {
        self.s3 = self.s3.with_read_limit(limit.clone());
        self.limit = limit;
        self
    }

    /// The limit its reads wait for, for what else is read to be sent through it.
    pub fn read_limit(&self) -> &ReadLimit {
        &self.limit
    }

    fn recipients(&self) -> Vec<&Recipient> {
        self.recipients.iter().collect()
    }

    /// The bucket this sender writes to.
    pub fn bucket(&self) -> &str {
        self.s3.bucket()
    }

    pub fn storage_class(&self) -> StorageClass {
        self.class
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
        self.send_path(data_key, src, None, encoding, role).await
    }

    /// As [`Sender::send_file`], if what is sealed has SHA-256 `sha256` (hex); else it fails with
    /// [`Error::Altered`] before anything is uploaded.
    pub async fn send_known_file(
        &self,
        data_key: &DataKey,
        src: &Path,
        sha256: &str,
        encoding: Encoding,
        role: FileRole,
    ) -> Result<FileRef> {
        self.send_path(data_key, src, Some(sha256), encoding, role)
            .await
    }

    async fn send_path(
        &self,
        data_key: &DataKey,
        src: &Path,
        sha256: Option<&str>,
        encoding: Encoding,
        role: FileRole,
    ) -> Result<FileRef> {
        let id = ObjectId::random();
        let key = data_key.object_key(&id);
        let (path, work, k) = (src.to_path_buf(), self.work_dir.clone(), key.clone());
        let (limit, _wanted) = self.limit.while_wanted();
        let sealed = blocking(move || {
            let input = limit.reader(std::fs::File::open(&path)?);
            seal_reader(&k, &id, encoding, input, &work)
        })
        .await?;
        if sha256.is_some_and(|want| want != hex(&sealed.1.data_sha256)) {
            return Err(Error::Altered(src.display().to_string()));
        }
        self.upload(id, key, encoding, role, &sealed).await
    }

    /// As [`Sender::send_file`], from a byte source of exactly `len` bytes (an engine segment,
    /// read as a stream so it stays pinned while it is read), under the caller's fresh `id`:
    /// the caller journals it before calling, so a crash mid-upload leaves a name to look up
    /// ([`Sender::verify_stream`]). Read, sealed and spooled in bounded memory, as a file is. A
    /// source that ends early or runs past `len` fails the send, so the [`FileRef`] can't name
    /// other bytes than the caller sized. The whole of it is sealed before the upload begins: an
    /// [`Error::Source`] means nothing was sent. Dropping the future ends a seal already running at
    /// its next read, which lets go of any pin the source holds and removes the temp file.
    pub async fn send_stream<R>(
        &self,
        data_key: &DataKey,
        id: ObjectId,
        src: R,
        len: u64,
        encoding: Encoding,
        role: FileRole,
    ) -> Result<FileRef>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
    {
        let key = data_key.object_key(&id);
        let sealed = self.seal_stream(&key, id, src, len, encoding).await?;
        self.upload(id, key, encoding, role, &sealed).await
    }

    /// Seal exactly `len` bytes of `src` under a fresh id, to be sent by [`Sender::send_sealed`]: for
    /// a source that must be let go of before the upload (a disk's snapshot). `src` is dropped when
    /// this returns. **Its pace is its own**: this sender's read limit counts only what is read after.
    /// Dropping the future doesn't end a seal already running: `src` must fail its next read then,
    /// and the temp file goes with it. A source that fails, ends early or runs past `len` is an
    /// [`Error::Source`].
    pub async fn seal_source<R>(
        &self,
        data_key: &DataKey,
        src: R,
        len: u64,
        encoding: Encoding,
    ) -> Result<SealedFile>
    where
        R: Read + Send + 'static,
    {
        let id = ObjectId::random();
        let key = data_key.object_key(&id);
        let (work, k) = (self.work_dir.clone(), key.clone());
        let sealed = blocking(move || seal_exactly(&k, &id, encoding, src, len, &work)).await?;
        Ok(SealedFile {
            id,
            key,
            encoding,
            sealed,
        })
    }

    /// Upload `file`. Sent again (the provider doesn't hold what it took), the same bytes go under
    /// the same name as another version, and the [`FileRef`] names that one.
    pub async fn send_sealed(&self, file: &SealedFile, role: FileRole) -> Result<FileRef> {
        let (key, encoding) = (file.key.clone(), file.encoding);
        self.upload(file.id, key, encoding, role, &file.sealed)
            .await
    }

    async fn seal_stream<R>(
        &self,
        key: &ObjectKey,
        id: ObjectId,
        src: R,
        len: u64,
        encoding: Encoding,
    ) -> Result<(TempFile, Sealed)>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
    {
        // The bridge must be made on the runtime; it then blocks the sealing thread, not it.
        let (limit, _wanted) = self.limit.while_wanted();
        let input = limit.reader(tokio_util::io::SyncIoBridge::new(src));
        let (work, k) = (self.work_dir.clone(), key.clone());
        blocking(move || seal_exactly(&k, &id, encoding, input, len, &work)).await
    }

    /// The newest version the provider holds as `o/<id>`, if any. Names are never reused, so
    /// for a file of ours that is its only one.
    pub async fn head_object(&self, id: &ObjectId) -> Result<Option<ObjectHead>> {
        Ok(self.s3.head(&names::object(id), None).await?)
    }

    /// Whether version `version_id` of `o/<id>` holds exactly what [`Sender::send_stream`] of
    /// `src` under `id` sends: for a send cut off between upload and journal, whose reply
    /// was lost. Sealing is deterministic (one key per id, chunk-counter nonces), so `src` is
    /// sealed again here, nothing uploaded, and the provider's bytes are downloaded and
    /// compared by SHA-256: the size alone could be any bytes. `Some` is the file as a
    /// record names it; `None` if the provider holds other bytes, or none.
    #[allow(clippy::too_many_arguments)]
    pub async fn verify_stream<R>(
        &self,
        data_key: &DataKey,
        id: ObjectId,
        version_id: &str,
        src: R,
        len: u64,
        encoding: Encoding,
        role: FileRole,
    ) -> Result<Option<FileRef>>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
    {
        let key = data_key.object_key(&id);
        let (tmp, sealed) = self.seal_stream(&key, id, src, len, encoding).await?;
        drop(tmp);
        let name = names::object(&id);
        let head = self.s3.head(&name, Some(version_id)).await?;
        if head.is_none_or(|h| h.size != sealed.info.sealed_len) {
            return Ok(None);
        }
        let scratch = scratch::temp(|| tempfile::TempDir::new_in(&self.work_dir))?;
        let got = scratch.path().join("sealed");
        self.s3
            .get_to_file(&name, version_id, &got, sealed.info.sealed_len)
            .await?;
        let (limit, _wanted) = self.limit.while_wanted();
        let sha = blocking(move || {
            let mut h = Sha256::new();
            std::io::copy(&mut limit.reader(std::fs::File::open(&got)?), &mut h)?;
            drop(scratch);
            Ok(h.finalize())
        })
        .await?;
        if sha[..] != sealed.info.sealed_sha256[..] {
            return Ok(None);
        }
        Ok(Some(file_ref(
            id,
            key,
            version_id.to_string(),
            encoding,
            role,
            &sealed,
        )))
    }

    /// Seal `entries` as one part list ([`crate::part_list`]) under its own key and upload it:
    /// what a record names, with [`FileRole::PartList`], in place of the parts.
    pub async fn send_part_list(
        &self,
        data_key: &DataKey,
        entries: Vec<FileRef>,
    ) -> Result<FileRef> {
        let id = ObjectId::random();
        let key = data_key.object_key(&id);
        let (work, k) = (self.work_dir.clone(), key.clone());
        let sealed =
            blocking(move || crate::part_list::seal_local(&k, &id, entries, &work)).await?;
        self.upload(id, key, Encoding::Zstd, FileRole::PartList, &sealed)
            .await
    }

    /// Upload a sealed temp file as `o/<id>` and describe it as a record will.
    async fn upload(
        &self,
        id: ObjectId,
        key: ObjectKey,
        encoding: Encoding,
        role: FileRole,
        (tmp, sealed): &(TempFile, Sealed),
    ) -> Result<FileRef> {
        let info = &sealed.info;
        let name = names::object(&id);
        let put = self.s3.put_file(&name, tmp.path(), self.class).await?;
        if put.size != info.sealed_len {
            return Err(Error::Mismatch {
                name,
                why: format!("sent {} bytes, provider took {}", info.sealed_len, put.size),
            });
        }
        Ok(file_ref(id, key, put.version_id, encoding, role, sealed))
    }

    /// The files of `files` the provider doesn't hold at exactly the named version and size,
    /// checked by a `HEAD` of each named version (a few at a time) before a record is written:
    /// cost follows the record, not the bucket. Empty means the record may go. For a few files
    /// (a database copy, or parts a listing left out); many go by [`Sender::check_listed`].
    pub async fn check_present<'a>(&self, files: &'a [FileRef]) -> Result<Vec<&'a FileRef>> {
        use futures_util::{StreamExt, TryStreamExt};
        let found: Vec<(&FileRef, bool)> = futures_util::stream::iter(files)
            .map(|f| async move {
                let head = self
                    .s3
                    .head(&names::object(&f.id), Some(&f.version_id))
                    .await
                    // S3 answers a file that isn't there with a 403, not a 404, unless the key
                    // may list: a refusal is never read as "missing".
                    .map_err(|e| self.denied(e, "s3:GetObject and s3:ListBucket"))?;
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
        // A big index's record runs to many MiB of JSON + age: off the async threads.
        let (recipients, r) = (self.recipients.clone(), r.clone());
        let body = blocking(move || {
            let refs: Vec<&Recipient> = recipients.iter().collect();
            record::seal_record(&refs, &r)
        })
        .await?;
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
        let (limit, _wanted) = self.limit.while_wanted();
        let tmp = blocking(move || {
            let refs: Vec<&Recipient> = recipients.iter().collect();
            let src = limit.reader(std::fs::File::open(&src)?);
            seal_control_store_local(&refs, src, &work)
        })
        .await?;
        Ok(self
            .s3
            .put_file(names::CONTROL_STORE, tmp.path(), self.class)
            .await?)
    }
}

/// The sealed bytes of `f`, not yet checked, in a directory of `work_dir` that goes with the first
/// of the two.
pub(crate) async fn download(
    s3: &S3Client,
    f: &FileRef,
    work_dir: &Path,
) -> Result<(DropAtNormal<tempfile::TempDir>, PathBuf)> {
    let scratch = scratch::temp(|| tempfile::TempDir::new_in(work_dir))?;
    let sealed = scratch.path().join("sealed");
    s3.get_to_file(&names::object(&f.id), &f.version_id, &sealed, f.sealed_size)
        .await?;
    Ok((scratch, sealed))
}

/// Download one file of a record, check it is exactly what the record says (size, SHA-256),
/// open it with the record's key and, for `Zstd`, decompress it, never writing more than the
/// record's `data_size`. The plaintext appears at `dst` (mode 0600, never replacing a file,
/// directory synced) only once all of that passed and the data's SHA-256 matched.
///
/// The sealed download goes to `work_dir`; the plaintext is written beside `dst`, so the two
/// may be on different filesystems. Dropping the future doesn't stop an open already running:
/// `dst` may still appear, but only ever fully checked.
pub async fn fetch_file(s3: &S3Client, f: &FileRef, work_dir: &Path, dst: &Path) -> Result<()> {
    let (scratch, sealed) = download(s3, f, work_dir).await?;
    let (f, dst) = (f.clone(), dst.to_path_buf());
    blocking(move || {
        open_local(&f, &sealed, &dst)?;
        drop(scratch);
        Ok(())
    })
    .await
}

/// [`fetch_file`] for a file nobody needs the plaintext of (a part the keeper reads back):
/// everything is checked, and only sealed bytes ever reach the disk.
pub async fn verify_file(s3: &S3Client, f: &FileRef, work_dir: &Path) -> Result<()> {
    let (scratch, sealed) = download(s3, f, work_dir).await?;
    let f = f.clone();
    blocking(move || {
        open_into(&f, &sealed, std::io::sink())?;
        drop(scratch);
        Ok(())
    })
    .await
}

/// Download and open the control store's version `version_id` of `size` bytes (a hand
/// restore picks one by upload date from the listing, which gives both) with the recovery or
/// keeper identity, into `dst` (as for [`fetch_file`]). Nothing records its opened size, so
/// the caller bounds it: `max_size` is the most the opened store may be.
pub async fn fetch_control_store(
    s3: &S3Client,
    version_id: &str,
    size: u64,
    max_size: u64,
    identity: Identity,
    work_dir: &Path,
    dst: &Path,
) -> Result<()> {
    let scratch = scratch::temp(|| tempfile::TempDir::new_in(work_dir))?;
    let sealed = scratch.path().join("sealed");
    s3.get_to_file(names::CONTROL_STORE, version_id, &sealed, size)
        .await?;
    let dst = dst.to_path_buf();
    blocking(move || {
        open_control_store_local(&identity, &sealed, max_size, &dst)?;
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

/// A file sealed and not sent yet ([`Sender::seal_source`]). Dropped, its temp file goes.
pub struct SealedFile {
    id: ObjectId,
    key: ObjectKey,
    encoding: Encoding,
    sealed: (TempFile, Sealed),
}

impl SealedFile {
    /// What it will be named at the provider ([`names::object`]).
    pub fn id(&self) -> ObjectId {
        self.id
    }
}

/// What sealing one file produced: the seal's own facts and the data's, read in one pass.
pub(crate) struct Sealed {
    pub(crate) info: SealedInfo,
    pub(crate) data_len: u64,
    pub(crate) data_sha256: [u8; 32],
}

fn file_ref(
    id: ObjectId,
    key: ObjectKey,
    version_id: String,
    encoding: Encoding,
    role: FileRole,
    sealed: &Sealed,
) -> FileRef {
    let info = &sealed.info;
    FileRef {
        id,
        version_id,
        role,
        sealed_size: info.sealed_len,
        sealed_sha256: hex(&info.sealed_sha256),
        inner_size: info.plain_len,
        encoding,
        data_size: sealed.data_len,
        data_sha256: hex(&sealed.data_sha256),
        key,
    }
}

/// A 0600 temp file in a work dir, removed when dropped, whatever the thread's priority: others'
/// commits wait for that ([`jkbase_pace::scratch`]).
pub(crate) type TempFile = DropAtNormal<tempfile::NamedTempFile>;

/// Writes `tmp` as a scratch file, never synced.
fn writer(tmp: &TempFile) -> Result<BufWriter<ScratchFile>> {
    let file = ScratchFile::of(tmp.as_file().try_clone()?);
    Ok(BufWriter::with_capacity(WRITE_BUFFER, file))
}

/// Seal (zstd first, for `Zstd`) everything `src` yields into a 0600 temp file in `work`.
pub(crate) fn seal_reader(
    key: &ObjectKey,
    id: &ObjectId,
    encoding: Encoding,
    src: impl Read,
    work: &Path,
) -> Result<(TempFile, Sealed)> {
    let tmp = scratch::temp(|| tempfile::NamedTempFile::new_in(work))?;
    let mut input = HashingReader::new(BufReader::new(src));
    let mut out = writer(&tmp)?;
    let info = match encoding {
        Encoding::None => jkbase_seal::seal(key, id, encoding, &mut input, &mut out)?,
        Encoding::Zstd => {
            let z = zstd::stream::read::Encoder::new(&mut input, ZSTD_LEVEL)?;
            jkbase_seal::seal(key, id, encoding, z, &mut out)?
        }
    };
    out.flush()?;
    drop(out);
    let (data_len, data_sha256) = input.finish();
    Ok((
        tmp,
        Sealed {
            info,
            data_len,
            data_sha256,
        },
    ))
}

/// [`seal_reader`] of a source that must hold `len` bytes: its own failures are [`Error::Source`].
fn seal_exactly(
    key: &ObjectKey,
    id: &ObjectId,
    encoding: Encoding,
    src: impl Read,
    len: u64,
    work: &Path,
) -> Result<(TempFile, Sealed)> {
    let mut src = ExactReader::new(src, len);
    let sealed = seal_reader(key, id, encoding, &mut src, work);
    sealed.map_err(|e| match e {
        Error::Io(e) | Error::Seal(SealError::Io(e)) if src.failed() => Error::Source(e),
        e => e,
    })
}

/// A 0600 temp file beside `dst`, so persisting it is a same-filesystem link.
pub(crate) fn temp_beside(dst: &Path) -> Result<tempfile::NamedTempFile> {
    let dir = dst.parent().filter(|p| !p.as_os_str().is_empty());
    Ok(tempfile::NamedTempFile::new_in(
        dir.unwrap_or(Path::new(".")),
    )?)
}

/// Sync `out`, link it at `dst` (never replacing a file) and sync the directory, so a
/// restore reported done survives a crash. If only the directory sync fails, `dst` exists
/// (fully checked) yet this errs: a retry then meets "exists", which is the safe outcome.
pub(crate) fn land(out: tempfile::NamedTempFile, dst: &Path) -> Result<()> {
    out.as_file().sync_all()?;
    out.persist_noclobber(dst).map_err(|e| Error::Io(e.error))?;
    let dir = dst.parent().filter(|p| !p.as_os_str().is_empty());
    std::fs::File::open(dir.unwrap_or(Path::new(".")))?.sync_all()?;
    Ok(())
}

/// Check a downloaded file against its record (SHA-256), open it, decompress if `Zstd`, and
/// only then put the plaintext at `dst` (0600, never replacing a file).
pub(crate) fn open_local(f: &FileRef, sealed: &Path, dst: &Path) -> Result<()> {
    let mut out = temp_beside(dst)?;
    drop(open_into(f, sealed, BufWriter::new(out.as_file_mut()))?);
    land(out, dst)
}

/// Check `sealed` against `f` (SHA-256 before any decryption), then open and decode it into
/// `w`, never writing past `f.data_size`, and check what came out. Hands `w` back; what it
/// received is trustworthy only once this returned `Ok`.
pub(crate) fn open_into<W: Write>(f: &FileRef, sealed: &Path, w: W) -> Result<W> {
    let mismatch = |why: &str| Error::Mismatch {
        name: names::object(&f.id),
        why: why.into(),
    };
    let mut h = Sha256::new();
    std::io::copy(&mut std::fs::File::open(sealed)?, &mut h)?;
    if hex(&h.finalize()) != f.sealed_sha256 {
        return Err(mismatch("sha256 differs from the record"));
    }
    let input = BufReader::new(std::fs::File::open(sealed)?);
    let capped = CappedWriter::new(w, f.data_size);
    let ((enc, inner), (w, len, sha)) = match f.encoding {
        Encoding::None => {
            let mut w = capped;
            let r = jkbase_seal::open(&f.key, &f.id, input, &mut w)?;
            (r, w.finish_into()?)
        }
        Encoding::Zstd => {
            let mut w = zstd::stream::write::Decoder::new(capped)?;
            let r = jkbase_seal::open(&f.key, &f.id, input, &mut w)?;
            w.flush()?;
            (r, w.into_inner().finish_into()?)
        }
    };
    if enc != f.encoding || inner != f.inner_size {
        return Err(mismatch("opened, but not as the record describes"));
    }
    if len != f.data_size || hex(&sha) != f.data_sha256 {
        return Err(mismatch("data differs from the record"));
    }
    Ok(w)
}

/// zstd, then an age envelope to `recipients`, into a 0600 temp file in `work`.
pub(crate) fn seal_control_store_local(
    recipients: &[&Recipient],
    src: impl Read,
    work: &Path,
) -> Result<TempFile> {
    let tmp = scratch::temp(|| tempfile::NamedTempFile::new_in(work))?;
    let z = zstd::stream::read::Encoder::new(BufReader::new(src), ZSTD_LEVEL)?;
    let mut out = writer(&tmp)?;
    envelope::seal_stream(recipients, z, &mut out)?;
    out.flush()?;
    drop(out);
    Ok(tmp)
}

pub(crate) fn open_control_store_local(
    identity: &Identity,
    sealed: &Path,
    max_size: u64,
    dst: &Path,
) -> Result<()> {
    let mut out = temp_beside(dst)?;
    {
        let capped = CappedWriter::new(BufWriter::new(out.as_file_mut()), max_size);
        let mut w = zstd::stream::write::Decoder::new(capped)?;
        let opened = envelope::open_stream(identity, std::fs::File::open(sealed)?, &mut w)
            .map_err(Error::from)
            .and_then(|_| Ok(w.flush()?));
        if w.get_ref().over() {
            return Err(Error::TooLarge { max: max_size });
        }
        opened?;
        w.into_inner().finish()?;
    }
    land(out, dst)
}

#[cfg(test)]
#[path = "transfer_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "sender_tests.rs"]
mod sender_tests;
