//! Uploads the engine's `send_pending` journal holds when a pass starts: a sender that died
//! (or whose send failed) after journalling them, their fate unknown. Each is looked
//! up at the provider by its file id:
//!
//! - **Not there:** nothing was locked, if nothing still will be. An upload that failed here may have
//!   left all its bytes on the way, and land after the provider said it has none. So the upload is
//!   counted in the tail, stays journalled and its version waits, until the provider says so again
//!   [`LookUps::landed`] after its first such answer. Then its entry is taken back out of the tail,
//!   and after that its row goes; the segment is sent again under a fresh id. A crash in between
//!   leaves the row: the upload is counted once more, and asked for again.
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
//!   don't. Asked for in vain for a day ([`LookUps::give_up`]), it is given up: counted already, its
//!   row goes and the segment is sent again. So no upload is in doubt for good, and only one the
//!   provider wouldn't tell of goes twice.
//!
//! Both times run from the first such answer this process got ([`Doubts`]), not from the journalled
//! start: an upload may have ended long after that, but surely before it was first asked for. A
//! restart begins them again: a server restarted within every hour takes nothing back, one restarted
//! within every day gives nothing up. The files in doubt then wait, and count, for longer.
//!
//! **Bounded** ([`LookUps`]): a pass asks for so many files, bytes and minutes at most, and the
//! next goes on where it stopped, round to the start. After [`MAX_VAIN`] unclear answers in a row it
//! asks no more, taking the provider for down: the rest are unclear too, and the next begins after
//! the last one asked for, so that no few the provider never tells of hide the others. An
//! incarnation's first pass in this process must have been through the whole journal before it
//! sends, as only then is every upload a crash left counted; a later one sends whatever is still in
//! doubt, as that was counted when it came to be.
//!
//! **What an outage costs a project.** While look-ups find the provider down nothing new is sent,
//! and unclear answers a pass ends with count as its first failures. So three uploads fail and are
//! counted, then nothing more is read or counted for a day; then those are given up and three more
//! fail, and so on each day. If the provider answers but takes no upload, three fail, then one a
//! pass, and each is taken back out of the tail once it is sure not to have landed: what is counted
//! is what failed within [`LookUps::landed`].
//!
//! Local bytes that can't be read prove nothing either, whatever is wrong with them: such an upload
//! is counted, so one damaged file never keeps the project's others from being sent. A server
//! that could read none right now ([`unread`]) ends the pass, and the upload stays pending. One whose
//! work dir fails it leaves the upload unclear too, but that says nothing of the provider: it isn't
//! taken for down, nor the upload given up.
//!
//! The size alone never finishes a send: any bytes of that length would pass, and a record
//! naming them would restore whatever they are.

use super::files_ledger::{count_files, take_back};
use super::files_send::{Incarnation, sent_segment};
use super::now_unix;
use super::send_version::unread;
use anyhow::{Context, Result};
use jkbase_backup::{Error as BackupError, FileRole, Sender};
use jkbase_control::store::Store;
use jkbase_objectstore::{ObjectError, ObjectStore, PendingSend, SentSegment, UnnamedSegment};
use jkbase_seal::{DataKey, Encoding, ObjectId, SealError};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::{Instant, timeout};
use tokio_util::io::StreamReader;
use tracing::warn;

/// Unclear answers in a row after which a pass asks no more.
pub(super) const MAX_VAIN: u64 = 3;
/// The slowest a check may read and download, in bytes a second: well under a third of the lowest
/// read limit, for bytes read twice.
const SLOWEST: u64 = 100_000;

/// How long an upload that ended here may still land: what the kernel sends on for a closed
/// connection, some 15 minutes at most, and a provider slow to finish what it has. None in tests but
/// where they say so, so that one round sends again what failed in the last.
const LANDED: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 60 * 60 });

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
    /// How long an upload is asked for in vain. A provider's outage is over by then, or its answer
    /// to this one file never comes.
    pub(crate) give_up: Duration,
    /// How long after the provider first had none of an upload it is sure never to get it.
    pub(crate) landed: Duration,
}

impl Default for LookUps {
    fn default() -> Self {
        Self {
            files: 64,
            bytes: 32_000_000,
            wall: Duration::from_secs(60),
            answer: Duration::from_secs(20),
            give_up: Duration::from_secs(24 * 60 * 60),
            landed: LANDED,
        }
    }
}

/// What this process remembers of an incarnation's uploads in doubt between its look-ups.
#[derive(Debug, Default)]
pub(crate) struct Doubts {
    /// The segment the next look-up goes on after.
    next: Option<String>,
    /// One has been through to the journal's end.
    walked: bool,
    /// By file id, those the provider had none of, or didn't tell of.
    since: HashMap<String, Since>,
}

/// When the provider first answered so of an upload.
#[derive(Debug, Default)]
struct Since {
    absent: Option<Instant>,
    /// With no clear answer after it.
    unclear: Option<Instant>,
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
    /// Uploads the provider hasn't got, but still might, counted to the tail.
    pub(crate) awaited: u64,
    /// Uploads still in doubt, counted to the tail.
    pub(crate) unclear: u64,
    /// Those of them given up, to be sent again.
    pub(crate) given_up: u64,
    /// Unclear answers in a row it ended with.
    pub(crate) vain: u64,
    /// So many that the provider looks to be down.
    pub(crate) down: bool,
    /// The ledger's tail moved.
    pub(crate) ledger: bool,
    /// The pass's bounds ended it before the journal's end.
    pub(crate) more: bool,
}

impl Resolved {
    pub(crate) fn any(&self) -> bool {
        self.finished + self.abandoned + self.counted + self.awaited + self.unclear > 0
    }
}

/// What the provider said of one upload.
enum Answer {
    Absent,
    /// It holds what the segment seals to, of this MD5.
    Whole(SentSegment, [u8; 16]),
    /// It holds something, of this size since then, that can't be named.
    Other(u64, u64),
    /// It didn't say.
    Unclear(anyhow::Error),
    /// This server couldn't check what it holds.
    Unchecked(anyhow::Error),
}

/// Resolve pending uploads of `store` from where `doubts` says, as many as `look` allows (module
/// docs). An error (this server's own) leaves the rest pending, and the project's pass sends
/// nothing.
pub(super) async fn resolve(
    (control, sender, look): (&Store, &Sender, LookUps),
    store: &ObjectStore,
    inc: &Incarnation,
    key: &DataKey,
    doubts: &mut Doubts,
) -> Result<Resolved> {
    let began = Instant::now();
    let now = now_unix();
    // Cut off, it begins afresh.
    let from = doubts.next.take();
    let mut pending = store.pending_sends(from.as_deref(), look.files).await?;
    let ahead = pending.len();
    let mut done = Resolved {
        more: ahead == look.files,
        ..Resolved::default()
    };
    if let Some(from) = from.filter(|_| !done.more) {
        let start = store.pending_sends(None, look.files - ahead).await?;
        pending.extend(start.into_iter().take_while(|p| p.segment <= from));
    }
    let (mut read, mut cut) = (0u64, false);
    let (mut last, mut last_asked) = (None, None);
    // To count, and those of them given up; and those that never arrived.
    let (mut in_doubt, mut given_up, mut absent) = (Vec::new(), Vec::new(), Vec::new());
    for (n, p) in pending.into_iter().enumerate() {
        if done.vain < MAX_VAIN {
            let answer = if last.is_some() && began.elapsed() >= look.wall {
                None
            } else {
                ask(sender, store, key, look, &p, &mut read).await?
            };
            let Some(answer) = answer else {
                // Those before where it began were all counted by earlier ones.
                done.more |= n < ahead;
                cut = true;
                break;
            };
            last_asked = Some(p.segment.clone());
            let at = Instant::now();
            let since = doubts.since.entry(p.file_id.clone()).or_default();
            match answer {
                Answer::Absent => {
                    done.vain = 0;
                    since.unclear = None;
                    let first = *since.absent.get_or_insert(at);
                    if at.duration_since(first) >= look.landed {
                        last = Some(p.segment.clone());
                        absent.push(p);
                        continue;
                    }
                    done.awaited += 1;
                }
                Answer::Unclear(e) => {
                    if done.unclear == 0 {
                        warn!(project = %inc.id, error = %format!("{e:#}"),
                            "off-host files: the provider didn't say whether an upload arrived; asked again next pass, its file waits. Others the pass finds are only counted");
                    }
                    done.vain += 1;
                    done.unclear += 1;
                    let first = *since.unclear.get_or_insert(at);
                    if at.duration_since(first) >= look.give_up {
                        given_up.push((p.segment.clone(), p.file_id.clone()));
                    }
                }
                Answer::Unchecked(e) => {
                    warn!(project = %inc.id, error = %format!("{e:#}"),
                        "off-host files: this server couldn't check an upload that arrived; tried again next pass, its file waits");
                    done.unclear += 1;
                }
                answer => {
                    done.vain = 0;
                    doubts.since.remove(&p.file_id);
                    settle(control, store, inc, &p, answer, &mut done).await?;
                    last = Some(p.segment);
                    continue;
                }
            }
        } else {
            done.unclear += 1;
        }
        last = Some(p.segment.clone());
        in_doubt.push((
            p.file_id,
            UnnamedSegment {
                segment: p.segment,
                sealed_bytes: p.sealed_size,
                files: 1,
                sent_unix: now,
            },
        ));
    }
    done.down = done.vain >= MAX_VAIN;
    // Before anything more is sent, and before any row goes.
    done.ledger |= count_files(control, inc, &in_doubt, now)?;
    // At the size each was counted at, if it was: only what never arrived is absent, and that was
    // never counted by anything but its row.
    let back: Vec<_> = absent
        .iter()
        .map(|p| (p.file_id.as_str(), p.sealed_size))
        .collect();
    done.ledger |= take_back(control, inc, &back, now)?;
    done.abandoned = absent.len() as u64;
    done.given_up = given_up.len() as u64;
    given_up.extend(absent.into_iter().map(|p| (p.segment, p.file_id)));
    if !given_up.is_empty() {
        let (rows, ids): (Vec<_>, Vec<_>) = given_up.into_iter().unzip();
        store.finish_group_send(Vec::new(), rows).await?;
        for id in &ids {
            doubts.since.remove(id);
        }
    }
    doubts.walked |= !done.more;
    // The journal's first walk is to count all of it, so it goes on past those only counted.
    doubts.next = if done.down && doubts.walked {
        last_asked
    } else {
        last.filter(|_| done.more || cut)
    };
    Ok(done)
}

/// Act on what the provider holds of `p`.
async fn settle(
    control: &Store,
    store: &ObjectStore,
    inc: &Incarnation,
    p: &PendingSend,
    answer: Answer,
    done: &mut Resolved,
) -> Result<()> {
    match answer {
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
        Answer::Absent | Answer::Unclear(_) | Answer::Unchecked(_) => {}
    }
    Ok(())
}

/// Ask the provider for `p`'s upload. `None` if checking what it holds would take more than `look`
/// leaves of the bytes `read` so far. An error is this server's own trouble.
async fn ask(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    look: LookUps,
    p: &PendingSend,
    read: &mut u64,
) -> Result<Option<Answer>> {
    let unclear = |e: anyhow::Error| Ok(Some(Answer::Unclear(e)));
    let id = match ObjectId::from_hex(&p.file_id) {
        Ok(id) => id,
        Err(e) => return unclear(anyhow::Error::new(e).context("a journalled upload's file id")),
    };
    let wait = look.answer;
    let head = match timeout(wait, sender.head_object(&id)).await {
        Ok(Ok(Some(head))) => head,
        Ok(Ok(None)) => return Ok(Some(Answer::Absent)),
        Ok(Err(e)) => return unclear(e.into()),
        Err(_) => return unclear(anyhow::anyhow!("no answer in {wait:?}")),
    };
    let after = read.saturating_add(p.sealed_size);
    if *read > 0 && after > look.bytes {
        return Ok(None);
    }
    *read = after;
    let wait = wait + Duration::from_secs(p.sealed_size / SLOWEST);
    let found = match timeout(wait, verify(sender, store, key, id, &head.version_id, p)).await {
        Ok(found) => found?,
        Err(_) => return unclear(anyhow::anyhow!("not checked in {wait:?}")),
    };
    Ok(Some(match found {
        Ok(Some((sent, md5))) => Answer::Whole(sent, md5),
        Ok(None) => Answer::Other(head.size, head.last_modified),
        Err(e) if ours(&e) => Answer::Unchecked(e.into()),
        Err(e) => Answer::Unclear(e.into()),
    }))
}

/// Whether `e`, met checking an upload, is this server's work dir's or threads', not the provider's.
fn ours(e: &BackupError) -> bool {
    matches!(
        e,
        BackupError::Io(_)
            | BackupError::Seal(SealError::Io(_))
            | BackupError::S3(jkbase_s3::Error::Io(_))
            | BackupError::Worker(_)
    )
}

/// The sent file `p`'s upload is, and the MD5 of what it holds, if version `version_id` holds
/// exactly what its live segment seals to under `id`. `None` when the version is no longer live, or
/// its segment's bytes can't be read here or differ. The inner error is the check's; the outer one
/// this server's own, reading the segment.
async fn verify(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    id: ObjectId,
    version_id: &str,
    p: &PendingSend,
) -> Result<Result<Option<(SentSegment, [u8; 16])>, BackupError>> {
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
        Err(e) => Ok(Err(e)),
    }
}

#[cfg(test)]
#[path = "files_resolve_outage_tests.rs"]
mod outage_tests;
#[cfg(test)]
#[path = "files_resolve_tests.rs"]
pub(super) mod tests;
#[cfg(test)]
#[path = "files_resolve_unclear_tests.rs"]
mod unclear_tests;
