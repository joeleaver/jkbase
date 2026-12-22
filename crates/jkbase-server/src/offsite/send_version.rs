//! One version's way off-host, for [`super::files_send`]'s passes: whether its bytes can be read
//! here, each segment's upload, its naming.
//!
//! **Whose fault a failure is** decides what it stops. Bytes this server can't read from its own
//! disk (a segment lost, cut short, or on bad sectors) are that one file's trouble, [`Unread`]:
//! the next file may be fine. Anything else (the provider, the work dir, a server out of file
//! handles) would likely meet the next file too, and is an error. A whole segment is read and
//! sealed before its upload begins, so one unreadable never leaves an upload in doubt.
//!
//! Only reading is judged. What a segment holds isn't compared with the hash the file was stored
//! under: bytes that changed on disk and kept their number are sent as they are.

use anyhow::Result;
use jkbase_backup::record::encoding_name;
use jkbase_backup::{Error as BackupError, FileRef, FileRole, Sender};
use jkbase_objectstore::{BackupJob, MarkOutcome, ObjectError, ObjectStore, SegRef, SentSegment};
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::io;
use std::time::Duration;
use tokio_util::io::StreamReader;

use super::files_send::SendReport;

/// How long a file found unreadable is left alone before it is tried again.
pub(super) const RETRY_SECS: u64 = 60 * 60;
/// Unreadable files a pass may try again and fail to read. The longest untried go first.
pub(super) const MAX_RETRIES: usize = 64;

/// Segment `segment` of a version couldn't be read here.
#[derive(Debug)]
pub(super) struct Unread {
    pub(super) segment: String,
    pub(super) error: io::Error,
}

/// How one version's send ended.
#[derive(Debug)]
pub(super) enum Sent {
    /// Every segment off-host and the engine asked to name it.
    Marked(MarkOutcome),
    /// Damage, or the tenant overwrote or deleted the key and its bytes were reclaimed: only the
    /// engine can tell ([`ObjectStore::note_unreadable`]).
    Unread(Unread),
}

/// Whether failing to read a local segment with `e` is that segment's trouble, not that of a
/// server short of file handles or memory.
pub(super) fn is_the_files(e: &io::Error) -> bool {
    !matches!(
        e.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM)
    )
}

/// The first of `todo` that can't even be opened at its size, before anything is booked,
/// journalled or uploaded for its version.
pub(super) async fn unopenable(store: &ObjectStore, todo: &[&SegRef]) -> Result<Option<Unread>> {
    for seg in todo {
        if let Err(e) = store.local_source(seg).await {
            return unread(seg, e).map(Some);
        }
    }
    Ok(None)
}

fn unread(seg: &SegRef, e: ObjectError) -> Result<Unread> {
    match e {
        ObjectError::Io(error) if is_the_files(&error) => Ok(Unread {
            segment: seg.id.clone(),
            error,
        }),
        e => Err(e.into()),
    }
}

/// Send `todo`, the segments of `job` not yet off-host, then name it (`files_send`'s module docs,
/// steps 3 and 4), counting each in `report`. The caller holds the booking and hands over or
/// lets go after.
pub(super) async fn send_version(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    job: &BackupJob,
    todo: &[&SegRef],
    report: &mut SendReport,
) -> Result<Sent> {
    for seg in todo {
        if let Some(unread) = send_segment(sender, store, key, job, seg).await? {
            return Ok(Sent::Unread(unread));
        }
        report.files += 1;
        report.bytes += jkbase_seal::sealed_len(seg.size)?;
    }
    Ok(Sent::Marked(store.mark_sent(job).await?))
}

/// Upload one segment as a new file: journalled under a fresh id, with the size it seals to,
/// before its first byte. If its bytes can't be read nothing was sent, and nothing is pending.
async fn send_segment(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    job: &BackupJob,
    seg: &SegRef,
) -> Result<Option<Unread>> {
    let id = ObjectId::random();
    let sealed = jkbase_seal::sealed_len(seg.size)?;
    store
        .begin_segment_send(job, &seg.id, &id.to_hex(), sealed)
        .await?;
    let src = match store.local_source(seg).await {
        Ok(src) => src,
        Err(e) => {
            store.abandon_segment_send(&seg.id).await?;
            return unread(seg, e).map(Some);
        }
    };
    let sent = sender
        .send_stream(
            key,
            id,
            StreamReader::new(src),
            seg.size,
            Encoding::None,
            FileRole::Part,
        )
        .await;
    let f = match sent {
        Ok(f) => f,
        Err(BackupError::Source(e)) => {
            store.abandon_segment_send(&seg.id).await?;
            return unread(seg, ObjectError::Io(e)).map(Some);
        }
        // This may follow an upload that landed: the row stays pending and the next pass asks
        // the provider.
        Err(e) => return Err(e.into()),
    };
    store
        .finish_segment_send(&seg.id, &sent_segment(&f))
        .await?;
    Ok(None)
}

/// A sent file in the engine's terms.
pub(crate) fn sent_segment(f: &FileRef) -> SentSegment {
    SentSegment {
        file_id: f.id.to_hex(),
        version_id: f.version_id.clone(),
        sealed_size: f.sealed_size,
        sealed_sha256: f.sealed_sha256.clone(),
        inner_size: f.inner_size,
        encoding: encoding_name(f.encoding).to_string(),
        data_size: f.data_size,
        data_sha256: f.data_sha256.clone(),
        list: None,
    }
}

/// Which files marked unreadable a pass tries again, so that one repaired is sent and all the
/// others cost next to nothing, however many there are.
pub(super) struct Retries {
    /// When the pass began: what it marks is marked as of then.
    pub(super) now: u64,
    /// Those last tried up to then, if any are due.
    up_to: Option<u64>,
    left: usize,
    time: Duration,
}

impl Retries {
    /// At `now`, spending at most `time` on ones that fail again.
    pub(super) async fn due(store: &ObjectStore, now: u64, time: Duration) -> Result<Self> {
        let oldest = store.unreadable_tried(MAX_RETRIES, now).await?;
        Ok(Self {
            now,
            up_to: oldest.map(|t| t.min(now.saturating_sub(RETRY_SECS))),
            left: MAX_RETRIES,
            time,
        })
    }

    /// Whether to pass over a file last tried at `t`. A time still to come, from a clock since
    /// set right, counts as long ago.
    pub(super) fn held(&self) -> impl Fn(u64) -> bool + Send + 'static {
        let (now, up_to) = (self.now, self.up_to.filter(|_| self.more()));
        move |t| up_to.is_none_or(|up_to| t <= now && t > up_to)
    }

    pub(super) fn more(&self) -> bool {
        self.left > 0 && !self.time.is_zero()
    }

    /// One failed again, after `took`.
    pub(super) fn failed(&mut self, took: Duration) {
        self.left = self.left.saturating_sub(1);
        self.time = self.time.saturating_sub(took);
    }
}
