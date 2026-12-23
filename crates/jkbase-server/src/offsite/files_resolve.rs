//! Uploads the engine's `send_pending` journal holds when a pass starts: a sender that died
//! (or whose send failed) after `begin_segment_send`, its upload's fate unknown. Each is looked
//! up at the provider by its file id before anything else of the project is sent:
//!
//! - **Not there:** nothing was locked. The row is abandoned; the segment goes again later
//!   under a fresh id.
//! - **There, and exactly what the live segment seals to:** the reply was lost, not the upload.
//!   Sealing is deterministic per id, so the local bytes are sealed again and compared with
//!   the provider's by SHA-256 ([`Sender::verify_stream`]); a match finishes the send. That the
//!   local bytes are still those the customer stored is judged when the version is named, by the
//!   MD5 taken here, as for any other upload.
//! - **There, but not provably ours** (other bytes, or the version is no longer live): it can't
//!   be named, but its bytes are locked for 30 days. It goes straight to the ledger's tail at
//!   the size the provider reports, then the row is abandoned. A crash in between re-adds it,
//!   which the tail skips by file id.
//!
//! Local bytes that can't be read prove nothing either, whatever is wrong with them: such an upload
//! is counted, so one damaged file never keeps the project's others from being sent. A server
//! that could read none right now ([`unread`]) ends the pass, and the upload stays pending.
//!
//! The size alone never finishes a send: any bytes of that length would pass, and a record
//! naming them would restore whatever they are.

use super::files_send::{Incarnation, sent_segment};
use super::now_unix;
use super::send_version::unread;
use anyhow::{Context, Result, bail};
use jkbase_backup::{Error as BackupError, FileRole, Sender};
use jkbase_control::store::{Store, TailEntry};
use jkbase_objectstore::{ObjectError, ObjectStore, PendingSend, SentSegment};
use jkbase_seal::{DataKey, Encoding, ObjectId};
use tokio_util::io::StreamReader;

/// Pending uploads one pass resolves: each may cost a provider lookup and a verify download.
/// A pass leaves at most one per version it tried, so the journal is normally far shorter.
const MAX_RESOLVE: usize = 64;

/// What resolving a project's journal did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Resolved {
    /// Uploads found whole at the provider and recorded as sent.
    pub(crate) finished: u64,
    /// Uploads the provider never got.
    pub(crate) abandoned: u64,
    /// Uploads at the provider that can't be named, counted to the tail.
    pub(crate) counted: u64,
    /// More are pending than one pass resolves: nothing is sent until they are.
    pub(crate) more: bool,
}

impl Resolved {
    pub(crate) fn any(&self) -> bool {
        self.finished + self.abandoned + self.counted > 0
    }
}

/// Resolve up to [`MAX_RESOLVE`] pending uploads of `store` (module docs). Stops at the first
/// error, which leaves the rest pending: the project's pass then sends nothing, as a segment
/// pending under one id can't be sent under another.
pub(super) async fn resolve(
    control: &Store,
    sender: &Sender,
    store: &ObjectStore,
    inc: &Incarnation,
    key: &DataKey,
) -> Result<Resolved> {
    let pending = store.pending_sends(None, MAX_RESOLVE).await?;
    let mut done = Resolved {
        more: pending.len() == MAX_RESOLVE,
        ..Resolved::default()
    };
    for p in pending {
        let id = ObjectId::from_hex(&p.file_id)
            .with_context(|| format!("pending send of {} has a bad file id", p.segment))?;
        let Some(head) = sender.head_object(&id).await? else {
            store.abandon_segment_send(&p.segment).await?;
            done.abandoned += 1;
            continue;
        };
        match verify(sender, store, key, id, &head.version_id, &p).await? {
            Some((sent, md5)) => {
                store.finish_segment_send(&p.segment, &sent, md5).await?;
                done.finished += 1;
            }
            None => {
                let entry = TailEntry {
                    file_id: &p.file_id,
                    bytes: head.size,
                    sent_unix: head.last_modified,
                };
                if control
                    .add_backup_tail(&inc.id, &inc.generation, &[entry], now_unix())?
                    .is_none()
                {
                    bail!("the project was deleted or recreated during the pass");
                }
                store.abandon_segment_send(&p.segment).await?;
                done.counted += 1;
            }
        }
    }
    Ok(done)
}

/// The sent file `p`'s upload is, and the MD5 of what it holds, if version `version_id` holds exactly what its live segment
/// seals to under `id`. `None` when the version is no longer live, or its segment's bytes can't be
/// read here or differ.
async fn verify(
    sender: &Sender,
    store: &ObjectStore,
    key: &DataKey,
    id: ObjectId,
    version_id: &str,
    p: &PendingSend,
) -> Result<Option<(SentSegment, [u8; 16])>> {
    let Some(seg) = &p.live else {
        return Ok(None);
    };
    let (src, md5) = match store.hashed_source(seg).await {
        Ok(src) => src,
        Err(e) => return unread(seg, e).map(|_| None),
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
        Ok(None) => Ok(None),
        Ok(Some(f)) => {
            let md5 = md5
                .await
                .context("a segment checked but not read to its end")?;
            Ok(Some((sent_segment(&f), md5)))
        }
        Err(BackupError::Source(e)) => unread(seg, ObjectError::Io(e)).map(|_| None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
#[path = "files_resolve_tests.rs"]
mod tests;
