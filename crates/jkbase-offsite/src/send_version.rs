//! One version's way off-host, for [`super::files_send`]'s passes: whether its bytes can be read
//! here, each segment's upload, its naming.
//!
//! **Whose fault a failure is** decides what it stops. Bytes this server can't read from its own
//! disk (a segment lost, cut short, or on bad sectors) are that one file's trouble, [`Unread`]:
//! the next file may be fine. Anything else (the provider, the work dir, a server out of file
//! handles) would likely meet the next file too, and is an error. A whole segment is read and
//! sealed before its upload begins, so one unreadable never leaves an upload in doubt.
//!
//! **What is read is checked** against the etag the file was stored under, so bytes that changed on
//! disk are never named as its backup. Each segment is hashed as it is sealed, and its MD5 kept
//! with its upload, so a send resumed later needs no second read:
//! - a file of one segment, or the last one of several, that shows the file altered fails its seal,
//!   and isn't uploaded; the segments before it were, as nothing recorded tells of one alone;
//! - the engine looks again as it names the version ([`ObjectStore::mark_sent`]), by what is
//!   recorded of the uploads: an earlier version named stays the backup.
//!
//! Such a file is marked and tried again as an unreadable one is, but said to be altered. Its
//! uploads are kept, named by nothing and sent once, until its bytes read right again
//! ([`unreadable`]) or it is replaced. Where the etag can't tell (`ObjectMeta::holds`), a version
//! is named all the same and counted as unchecked.

use anyhow::Result;
use jkbase_backup::record::encoding_name;
use jkbase_backup::{Error as BackupError, FileRef, FileRole, Sender};
use jkbase_objectstore::{Altered, BackupJob, ObjectError, ObjectStore, SegRef, SentSegment};
use jkbase_pace::ReadLimit;
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::io;
use std::time::Duration;
use tokio_util::io::StreamReader;
use tracing::warn;

use super::files_send::SendReport;

/// How long a file found unreadable is left alone before it is tried again.
pub(super) const RETRY_SECS: u64 = 60 * 60;
/// Unreadable files a pass may try again and fail to read. The longest untried go first.
pub(super) const MAX_RETRIES: usize = 64;

/// Segment `segment` of a version couldn't be read here, or the version's bytes, read, aren't those
/// stored: [`Altered`], and `segment` is only its first.
#[derive(Debug)]
pub(super) struct Unread {
    pub(super) segment: String,
    pub(super) error: io::Error,
}

impl Unread {
    pub(super) fn altered(job: &BackupJob) -> Self {
        Self {
            segment: job.segments[0].id.clone(),
            error: Altered::error(),
        }
    }

    /// Mark `job` as found so at `now`. False if it is no longer live: the tenant's change, and no
    /// fault of the disk.
    pub(super) async fn note(
        &self,
        store: &ObjectStore,
        job: &BackupJob,
        now: u64,
    ) -> Result<bool> {
        Ok(match Altered::is(&self.error) {
            true => store.note_altered(job, now).await?,
            false => store.note_unreadable(job, Some(now)).await?,
        })
    }

    /// Count it in `report`, and log the first of its kind.
    pub(super) fn report(&self, project: &str, report: &mut SendReport) {
        report.unreadable += 1;
        if Altered::is(&self.error) {
            report.altered += 1;
            if report.altered == 1 {
                warn!(project, segment = %self.segment,
                    "off-host files: a file's bytes on this server's disk are not those it was stored with, so it isn't backed up as it is now; others the pass finds are only counted");
            }
        } else if report.unreadable - report.altered == 1 {
            warn!(project, segment = %self.segment, error = %self.error,
                "off-host files: a file can't be read from this server's disk, so it can't be backed up; others the pass finds are only counted");
        }
    }
}

/// How one version's send ended.
#[derive(Debug)]
pub(super) enum Sent {
    /// Every segment off-host and the engine asked to name it.
    Marked,
    /// Damage, or the tenant overwrote or deleted the key and its bytes were reclaimed: only the
    /// engine can tell ([`ObjectStore::note_unreadable`]).
    Unread(Unread),
    /// Read well, but the tenant overwrote or deleted the key meanwhile: nothing was sent.
    Gone,
}

/// Whether failing to read a local segment with `e` is that segment's trouble, not that of a
/// server short of file handles or memory.
fn is_the_files(e: &io::Error) -> bool {
    !matches!(
        e.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM)
    )
}

/// The segments of `job` not yet off-host, by their place in it.
fn unsent(job: &BackupJob) -> Vec<usize> {
    let sent = |n: &usize| job.uploaded.contains(&job.segments[*n].id);
    (0..job.segments.len()).filter(|n| !sent(n)).collect()
}

/// What sending the rest of `job` uploads, sealed.
pub(super) fn sealed_bytes(job: &BackupJob) -> Result<u64> {
    unsent(job).into_iter().try_fold(0u64, |sum, n| {
        Ok(sum.saturating_add(jkbase_seal::sealed_len(job.segments[n].size)?))
    })
}

/// What of `job`'s segments not yet off-host is found unreadable before anything is booked,
/// journalled or uploaded for it: that they open at their size, or, of a file marked, that they
/// read to the end, no faster than `limit`, and the file is what was stored, where its etag tells.
/// Only then may such a one stand at the limit like any other: one that opens and fails when read
/// would hold up the rest there each time it was tried. It costs those files a second read. Like an
/// upload it runs to its end, or the largest could never be found repaired; a delete cuts it.
///
/// A marked file may read right again and yet have uploads that didn't: those are let go of, and
/// `job` has them to send again.
pub(super) async fn unreadable(
    store: &ObjectStore,
    job: &mut BackupJob,
    limit: &ReadLimit,
) -> Result<Option<Unread>> {
    let unsent = unsent(job);
    if job.unreadable_unix.is_none() {
        for n in unsent {
            let seg = &job.segments[n];
            if let Err(e) = store.local_source(seg).await {
                return unread(seg, e).map(Some);
            }
        }
        return Ok(None);
    }
    let mut read = job.clone();
    // Those uploaded only if by what was read for that the file is altered: which of its segments
    // are, reading them all again tells.
    let uploaded = (0..job.segments.len()).filter(|n| !unsent.contains(n));
    for part in [unsent.clone(), uploaded.collect()] {
        for n in part {
            let seg = &job.segments[n];
            match store.local_md5(seg, limit).await {
                Ok(md5) => read.md5s[n] = Some(md5),
                Err(e) => return unread(seg, e).map(Some),
            }
        }
        if read.holds() != Some(false) {
            break;
        }
    }
    if read.holds() == Some(false) {
        return Ok(Some(Unread::altered(job)));
    }
    let mut bad = Vec::new();
    for (n, seg) in job.segments.iter().enumerate() {
        if job.md5s[n].is_some() && job.md5s[n] != read.md5s[n] {
            job.md5s[n] = None;
            bad.push(seg.id.clone());
        }
    }
    if !bad.is_empty() {
        store.discard_uploads(job, &bad).await?;
        job.uploaded.retain(|id| !bad.contains(id));
    }
    Ok(None)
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

/// Send the segments of `job` not yet off-host, then name it (`files_send`'s module docs, steps 3
/// and 4), counting each in `report`. The caller holds the booking and hands over or lets go after.
pub(super) async fn send_version(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    mut job: BackupJob,
    report: &mut SendReport,
) -> Result<Sent> {
    let left = unsent(&job);
    let mut outcome = None;
    for &n in &left {
        let (sent, md5) = match upload_segment(sender, store, key, &job, n).await? {
            Ok(uploaded) => uploaded,
            Err(unread) => return Ok(Sent::Unread(unread)),
        };
        let seg = &job.segments[n].id;
        if left.last() == Some(&n) {
            // With the naming, in one commit.
            outcome = Some(store.finish_version_send(&job, seg, &sent, md5).await?);
        } else {
            store.finish_segment_send(seg, &sent, md5).await?;
        }
        job.md5s[n] = Some(md5);
        report.files += 1;
        report.bytes += jkbase_seal::sealed_len(job.segments[n].size)?;
    }
    let outcome = match outcome {
        Some(o) => o,
        None => store.mark_sent(&job).await?, // all of it was off-host already
    };
    Ok(match report.marked(outcome) {
        true => Sent::Marked,
        false => Sent::Unread(Unread::altered(&job)),
    })
}

/// Upload segment `n` of `job` as a new file: journalled under a fresh id, with the size it seals
/// to, before its first byte. Returns what the caller is to record as sent, and its MD5. If its
/// bytes can't be read, or are the last to show the file altered, nothing was sent, and nothing is
/// pending.
async fn upload_segment(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    job: &BackupJob,
    n: usize,
) -> Result<Result<(SentSegment, [u8; 16]), Unread>> {
    let seg = &job.segments[n];
    let id = ObjectId::random();
    let sealed = jkbase_seal::sealed_len(seg.size)?;
    store
        .begin_segment_send(job, &seg.id, &id.to_hex(), sealed)
        .await?;
    match put_segment(sender, store, key, job, n, id).await {
        Put::Done(sent, md5) => Ok(Ok((sent, md5))),
        Put::Local(e) => {
            store.abandon_segment_send(&seg.id).await?;
            unread(seg, e).map(Err)
        }
        // The row stays pending and the next pass asks the provider.
        Put::Doubt(e) => Err(e),
    }
}

/// How an upload ended.
pub(super) enum Put {
    /// At the provider, read with this MD5.
    Done(SentSegment, [u8; 16]),
    /// This server's reading failed before a byte left: nothing was sent.
    Local(ObjectError),
    /// It may or may not have arrived.
    Doubt(anyhow::Error),
}

/// Upload segment `n` of `job` as `id`, journalled already.
pub(super) async fn put_segment(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    job: &BackupJob,
    n: usize,
    id: ObjectId,
) -> Put {
    let seg = &job.segments[n];
    let (src, md5) = match store.checked_source(job, n).await {
        Ok(src) => src,
        Err(e) => return Put::Local(e),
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
    match sent {
        Ok(f) => match md5.await {
            Ok(md5) => Put::Done(sent_segment(&f), md5),
            Err(e) => {
                Put::Doubt(anyhow::Error::new(e).context("a segment sent but not read to its end"))
            }
        },
        Err(BackupError::Source(e)) => Put::Local(ObjectError::Io(e)),
        Err(e) => Put::Doubt(e.into()),
    }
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
