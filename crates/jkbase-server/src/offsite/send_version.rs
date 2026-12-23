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
//! under: bytes that changed on disk and kept their number are sent as they are. But for a file
//! already found unreadable, whose disk is in doubt ([`unreadable`]).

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
fn is_the_files(e: &io::Error) -> bool {
    !matches!(
        e.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM)
    )
}

/// What of `todo`, the segments of `job` not yet off-host, is found unreadable before anything is
/// booked, journalled or uploaded for it: that they open at their size, or, of a file marked
/// unreadable, that they read to the end and are what was stored, where its etag tells. Only then
/// may such a one stand at the limit like any other: one that opens and fails when read would hold
/// up the rest there each time it was tried. It costs those files a second read. Like an upload it
/// runs to its end, or the largest could never be found repaired; a delete cuts it.
pub(super) async fn unreadable(
    store: &ObjectStore,
    job: &BackupJob,
    todo: &[&SegRef],
) -> Result<Option<Unread>> {
    if job.unreadable_unix.is_none() {
        for seg in todo {
            if let Err(e) = store.local_source(seg).await {
                return unread(seg, e).map(Some);
            }
        }
        return Ok(None);
    }
    let mut md5s = Vec::with_capacity(todo.len());
    for seg in todo {
        match store.local_md5(seg).await {
            Ok(md5) => md5s.push(md5),
            Err(e) => return unread(seg, e).map(Some),
        }
    }
    // The etag is of all segments together: with some sent already it tells nothing.
    let whole = todo.len() == job.segments.len();
    Ok(
        (whole && job.meta.holds(&md5s) == Some(false)).then(|| Unread {
            segment: job.segments[0].id.clone(),
            error: io::Error::other("the file's bytes are not those it was stored with"),
        }),
    )
}

/// `e`, met reading `seg`, as that segment's own trouble, or an error if it is the server's.
pub(super) fn unread(seg: &SegRef, e: ObjectError) -> Result<Unread> {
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
    /// Those last tried up to then, if any are due: the [`MAX_RETRIES`] longest untried.
    up_to: Option<u64>,
    /// Some of them were readable again, so there may be room for the next ones.
    stale: bool,
    /// Tried in vain.
    pub(super) vain: u64,
    time: Duration,
}

impl Retries {
    /// At `now`, spending at most `time` on ones that fail again.
    pub(super) async fn due(store: &ObjectStore, now: u64, time: Duration) -> Result<Self> {
        let mut retries = Self {
            now,
            up_to: None,
            stale: true,
            vain: 0,
            time,
        };
        retries.move_on(store).await?;
        Ok(retries)
    }

    /// Take in the next longest untried in place of those readable again, if any were: after an
    /// outage each pass sends all it may, not the same few. Those tried in vain are marked as of
    /// this pass, so none comes round twice in it.
    pub(super) async fn move_on(&mut self, store: &ObjectStore) -> Result<()> {
        if self.stale && self.more() {
            let oldest = store.unreadable_tried(MAX_RETRIES, self.now).await?;
            self.up_to = oldest.map(|t| t.min(self.now.saturating_sub(RETRY_SECS)));
            self.stale = false;
        }
        Ok(())
    }

    /// Whether to pass over a file last tried at `t`. A time still to come, from a clock since
    /// set right, counts as long ago.
    pub(super) fn held(&self) -> impl Fn(u64) -> bool + Send + 'static {
        let (now, up_to) = (self.now, self.up_to.filter(|_| self.more()));
        move |t| up_to.is_none_or(|up_to| t <= now && t > up_to)
    }

    pub(super) fn more(&self) -> bool {
        self.vain < MAX_RETRIES as u64 && !self.time.is_zero()
    }

    /// One reads well again.
    pub(super) fn readable(&mut self) {
        self.stale = true;
    }

    /// One failed again, after `took`.
    pub(super) fn failed(&mut self, took: Duration) {
        self.vain += 1;
        self.time = self.time.saturating_sub(took);
    }
}
