//! Uploads the engine's `send_pending` journal holds when a pass starts: a sender that died
//! (or whose send failed) after journalling them, their fate unknown. Each is looked
//! up at the provider by its file id:
//!
//! - **Not there:** nothing was locked. The row is abandoned; the segment goes again later
//!   under a fresh id.
//! - **There, and exactly what the live segment seals to:** the reply was lost, not the upload.
//!   Sealing is deterministic per id, so the local bytes are sealed again and compared with
//!   the provider's by SHA-256 ([`Sender::verify_stream`]); a match finishes the send. That the
//!   local bytes are still those the customer stored is judged when the version is named, by the
//!   MD5 taken here, as for any other upload.
//! - **There, but not provably ours** (another size, other bytes, or the version is no longer
//!   live): it can't be named, but its bytes are locked for 30 days. It goes straight to the
//!   ledger's tail at the size the provider reports, then the row is abandoned. A crash in between
//!   re-adds it, which the tail skips by file id.
//! - **No clear answer** (an error, a refusal, no reply in time, a download cut short): nothing is
//!   known, so nothing is recorded. It is counted in the tail as if it had arrived, stays
//!   journalled, and is asked for again by the next pass; its version waits, the project's others
//!   don't. Unclear for a day ([`LookUps::give_up`]), it is given up: counted already, its row goes
//!   and the segment is sent again. So no upload is in doubt for good, and only one the provider
//!   wouldn't tell of goes twice.
//!
//! **Bounded** ([`LookUps`]): a pass asks for so many files, bytes and minutes at most, and the
//! next goes on where it stopped. After [`MAX_VAIN`] unclear answers in a row it asks no more,
//! taking the provider for down: the rest are unclear too. An incarnation's first pass in this
//! process must have been through the whole journal before it sends, as only then is every upload a
//! crash left counted; a later one sends whatever is still in doubt, as that was counted when it
//! came to be.
//!
//! Local bytes that can't be read prove nothing either, whatever is wrong with them: such an upload
//! is counted, so one damaged file never keeps the project's others from being sent. A server
//! that could read none right now ([`unread`]) ends the pass, and the upload stays pending.
//!
//! The size alone never finishes a send: any bytes of that length would pass, and a record
//! naming them would restore whatever they are.

use super::files_ledger::count_files;
use super::files_send::{Incarnation, sent_segment};
use super::now_unix;
use super::send_version::unread;
use anyhow::{Context, Result};
use jkbase_backup::{Error as BackupError, FileRole, Sender};
use jkbase_control::store::Store;
use jkbase_objectstore::{ObjectError, ObjectStore, PendingSend, SentSegment, UnnamedSegment};
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::time::Duration;
use tokio::time::{Instant, timeout};
use tokio_util::io::StreamReader;
use tracing::warn;

/// Unclear answers in a row after which a pass asks no more.
pub(super) const MAX_VAIN: u64 = 3;
/// The slowest a check may read and download, in bytes a second: well under a third of the lowest
/// read limit, for bytes read twice.
const SLOWEST: u64 = 100_000;

/// How much one pass may look up. At least one file, whatever its size: a version is as large as
/// its owner likes, and checking it takes about as long as sending it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LookUps {
    pub(crate) files: usize,
    /// Sealed bytes downloaded to check.
    pub(crate) bytes: u64,
    /// No other file is asked for past it.
    pub(crate) wall: Duration,
    /// Longest wait for whether a file is there, and, with a second for each 100 KB, for its check.
    pub(crate) answer: Duration,
    /// How long an upload may stay in doubt. A provider's outage is over by then, or its answer to
    /// this one file never comes.
    pub(crate) give_up: Duration,
}

impl Default for LookUps {
    fn default() -> Self {
        Self {
            files: 64,
            bytes: 32_000_000,
            wall: Duration::from_secs(60),
            answer: Duration::from_secs(20),
            give_up: Duration::from_secs(24 * 60 * 60),
        }
    }
}

/// What resolving a project's journal did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Resolved {
    /// Uploads found whole at the provider and recorded as sent.
    pub(crate) finished: u64,
    /// Uploads the provider never got.
    pub(crate) abandoned: u64,
    /// Uploads at the provider that can't be named, counted to the tail.
    pub(crate) counted: u64,
    /// Uploads still in doubt, counted to the tail.
    pub(crate) unclear: u64,
    /// Those of them given up, to be sent again.
    pub(crate) given_up: u64,
    /// The provider looks to be down.
    pub(crate) down: bool,
    /// The ledger's tail moved.
    pub(crate) ledger: bool,
    /// The pass's bounds ended it before the journal's end.
    pub(crate) more: bool,
}

impl Resolved {
    pub(crate) fn any(&self) -> bool {
        self.finished + self.abandoned + self.counted + self.unclear > 0
    }
}

/// What the provider said of one upload.
enum Answer {
    Absent,
    /// It holds what the segment seals to, of this MD5.
    Whole(SentSegment, [u8; 16]),
    /// It holds something, of this size since then, that can't be named.
    Other(u64, u64),
}

/// Resolve pending uploads of `store` after segment `after`, as many as `look` allows (module
/// docs). Returns where the next pass goes on, if not from the start. An error (this server's own)
/// leaves the rest pending, and the project's pass sends nothing.
pub(super) async fn resolve(
    (control, sender, look): (&Store, &Sender, LookUps),
    store: &ObjectStore,
    inc: &Incarnation,
    key: &DataKey,
    after: Option<&str>,
) -> Result<(Resolved, Option<String>)> {
    let began = Instant::now();
    let now = now_unix();
    let pending = store.pending_sends(after, look.files).await?;
    let mut done = Resolved {
        more: pending.len() == look.files,
        ..Resolved::default()
    };
    let (mut bytes, mut vain, mut last) = (0u64, 0u64, None);
    let (mut unclear, mut given_up) = (Vec::new(), Vec::new());
    for p in pending {
        let past = began.elapsed() >= look.wall || bytes.saturating_add(p.sealed_size) > look.bytes;
        if last.is_some() && past && vain < MAX_VAIN {
            done.more = true;
            break;
        }
        last = Some(p.segment.clone());
        let asked = vain < MAX_VAIN;
        if asked {
            bytes = bytes.saturating_add(p.sealed_size);
            match ask(sender, store, key, look.answer, &p).await? {
                Ok(answer) => {
                    vain = 0;
                    settle(control, store, inc, &p, answer, &mut done).await?;
                    continue;
                }
                Err(e) => {
                    vain += 1;
                    if done.unclear == 0 {
                        warn!(project = %inc.id, error = %format!("{e:#}"),
                            "off-host files: the provider didn't say whether an upload arrived; asked again next pass, its file waits. Others the pass finds are only counted");
                    }
                }
            }
        }
        done.unclear += 1;
        // A clock set right since may have journalled it in the future.
        if asked && now.abs_diff(p.since) >= look.give_up.as_secs() {
            given_up.push(p.segment.clone());
        }
        unclear.push((
            p.file_id,
            UnnamedSegment {
                segment: p.segment,
                sealed_bytes: p.sealed_size,
                files: 1,
                sent_unix: now,
            },
        ));
    }
    done.down = vain >= MAX_VAIN;
    // Before anything more is sent, and before any row goes.
    done.ledger |= count_files(control, inc, &unclear, now)?;
    if !given_up.is_empty() {
        done.given_up = given_up.len() as u64;
        store.finish_group_send(Vec::new(), given_up).await?;
    }
    let next = last.filter(|_| done.more);
    Ok((done, next))
}

/// Act on the provider's clear answer for `p`.
async fn settle(
    control: &Store,
    store: &ObjectStore,
    inc: &Incarnation,
    p: &PendingSend,
    answer: Answer,
    done: &mut Resolved,
) -> Result<()> {
    match answer {
        Answer::Absent => {
            store.abandon_segment_send(&p.segment).await?;
            done.abandoned += 1;
        }
        Answer::Whole(sent, md5) => {
            store.finish_segment_send(&p.segment, &sent, md5).await?;
            done.finished += 1;
        }
        Answer::Other(size, since) => {
            let file = UnnamedSegment {
                segment: p.segment.clone(),
                sealed_bytes: size,
                files: 1,
                sent_unix: since,
            };
            done.ledger |= count_files(control, inc, &[(p.file_id.clone(), file)], now_unix())?;
            store.abandon_segment_send(&p.segment).await?;
            done.counted += 1;
        }
    }
    Ok(())
}

/// Ask the provider for `p`'s upload. The inner error is an unclear answer; the outer one this
/// server's own trouble.
async fn ask(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    wait: Duration,
    p: &PendingSend,
) -> Result<Result<Answer>> {
    let id = match ObjectId::from_hex(&p.file_id) {
        Ok(id) => id,
        Err(e) => return Ok(Err(e).context("a journalled upload has a bad file id")),
    };
    let head = match timeout(wait, sender.head_object(&id)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Ok(None)) => return Ok(Ok(Answer::Absent)),
        Ok(Err(e)) => return Ok(Err(e.into())),
        Err(_) => return Ok(Err(anyhow::anyhow!("no answer in {wait:?}"))),
    };
    let wait = wait + Duration::from_secs(p.sealed_size / SLOWEST);
    Ok(
        match timeout(wait, verify(sender, store, key, id, &head.version_id, p)).await {
            Ok(found) => found?.map(|whole| match whole {
                Some((sent, md5)) => Answer::Whole(sent, md5),
                None => Answer::Other(head.size, head.last_modified),
            }),
            Err(_) => Err(anyhow::anyhow!("not checked in {wait:?}")),
        },
    )
}

/// The sent file `p`'s upload is, and the MD5 of what it holds, if version `version_id` holds
/// exactly what its live segment seals to under `id`. `None` when the version is no longer live, or
/// its segment's bytes can't be read here or differ. Errors as [`ask`]'s.
async fn verify(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    id: ObjectId,
    version_id: &str,
    p: &PendingSend,
) -> Result<Result<Option<(SentSegment, [u8; 16])>>> {
    let Some(seg) = &p.live else {
        return Ok(Ok(None));
    };
    let (src, md5) = match store.hashed_source(seg).await {
        Ok(src) => src,
        Err(e) => return unread(seg, e).map(|_| Ok(None)),
    };
    let found = sender
        .verify_stream(
            key,
            id,
            version_id,
            StreamReader::new(src),
            seg.size,
            Encoding::None,
            FileRole::Part,
        )
        .await;
    match found {
        Ok(None) => Ok(Ok(None)),
        Ok(Some(f)) => {
            let md5 = md5
                .await
                .context("a segment checked but not read to its end")?;
            Ok(Ok(Some((sent_segment(&f), md5))))
        }
        Err(BackupError::Source(e)) => unread(seg, ObjectError::Io(e)).map(|_| Ok(None)),
        Err(e) => Ok(Err(e.into())),
    }
}

#[cfg(test)]
#[path = "files_resolve_tests.rs"]
pub(super) mod tests;
#[cfg(test)]
#[path = "files_resolve_unclear_tests.rs"]
mod unclear_tests;
