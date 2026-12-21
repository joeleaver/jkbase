//! The segment sender's side of the backup ledger (`jkbase_control::store::backup_ledger`):
//! what a project's copies name off-host, the tail of sent files nothing names any more, and
//! the reservation each send holds while its bytes are in flight.
//!
//! **Order** (P0-LED-1): an outbox row reaches the tail BEFORE the named total drops, and a
//! reservation is given back only AFTER the named total grew. A crash in between counts a file
//! twice, never not at all: the limit only ever errs toward refusing a send, and every byte
//! the provider locks is counted until its lock runs out.

use super::files_send::Incarnation;
use super::now_unix;
use anyhow::{Result, bail};
use jkbase_control::store::{LedgerOwner, Reserve, Store, TailEntry};
use jkbase_objectstore::ObjectStore;
use tracing::warn;

/// Outbox rows moved to the tail per index read.
const DRAIN: usize = 256;
/// Most outbox reads in one hand-over. A tenant deleting faster than this drains leaves the
/// rest for the next hand-over, and the named total waits with them (see [`hand_over`]).
const MAX_DRAINS: usize = 64;

/// A send's booking against its owner's limit, given back however the send ends: dropped on
/// error, on a delete's drain, and after [`hand_over`] on success.
pub(super) struct Held<'a> {
    control: &'a Store,
    owner: LedgerOwner<'a>,
    bytes: u64,
    files: u64,
}

impl<'a> Held<'a> {
    /// Book `bytes` and `files` for `owner`, or `None` if they don't fit: the ledger has
    /// recorded the refusal (and any level change) itself.
    pub(super) fn take(
        control: &'a Store,
        owner: LedgerOwner<'a>,
        bytes: u64,
        files: u64,
    ) -> Result<Option<Self>> {
        Ok(
            match control.reserve_backup(owner, bytes, files, now_unix())? {
                Reserve::Granted => Some(Self {
                    control,
                    owner,
                    bytes,
                    files,
                }),
                Reserve::Refused => None,
            },
        )
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Err(e) = self
            .control
            .release_backup(self.owner, self.bytes, self.files)
        {
            // Left booked until the next start resets it: refuses early, never over-sends.
            warn!(error = %e, "off-host files: giving back a reservation failed");
        }
    }
}

/// Move `store`'s outbox to the tail of `inc`, then set its named total. The total is read
/// FIRST: a version a tenant unnames meanwhile is then in both, never in neither. With rows
/// left over (a tenant unnaming faster than [`MAX_DRAINS`] reads), the total is left as it
/// was: it may still name what the left-over rows hold, which errs toward counting them twice.
pub(super) async fn hand_over(
    control: &Store,
    store: &ObjectStore,
    inc: &Incarnation,
) -> Result<()> {
    let (bytes, files) = store.backup_named().await?;
    for _ in 0..MAX_DRAINS {
        let rows = store.drain_unnamed(DRAIN).await?;
        let entries: Vec<_> = rows
            .iter()
            .map(|(id, r)| TailEntry {
                file_id: id,
                bytes: r.sealed_bytes,
                sent_unix: r.sent_unix,
            })
            .collect();
        if !entries.is_empty()
            && control
                .add_backup_tail(&inc.id, &inc.generation, &entries, now_unix())?
                .is_none()
        {
            bail!("the project was deleted or recreated during the pass");
        }
        let ids: Vec<String> = rows.into_iter().map(|(id, _)| id).collect();
        // Recorded first: a crash before this forget re-adds rows the ledger skips by file id.
        store.forget_unnamed(&ids).await?;
        if ids.len() < DRAIN {
            if !control.set_backup_named(&inc.id, &inc.generation, bytes, files)? {
                bail!("the project was deleted or recreated during the pass");
            }
            return Ok(());
        }
    }
    Ok(())
}
