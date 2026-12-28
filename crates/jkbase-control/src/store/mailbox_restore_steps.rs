//! Managed mailboxes: what whoever carries out the steps after a restore (jkbase-server
//! `mail_vm/after_restore.rs`) notes in [`Restore`] beside its lists: a try that failed, the operator's
//! word to drop the queue, and that no letter is parked any more. None of it opens the plane.

use super::mailbox_plane::entry;
use super::mailbox_restore::plain;
use super::*;

/// The tries that failed since the hold began. The plane stays `starting`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepsFailure {
    /// Of the last one.
    pub why: String,
    pub first_unix: u64,
    pub last_unix: u64,
    pub times: u64,
}

/// The operator gave up what waited in the copy's queue, letters to the project's own mailboxes too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueDropped {
    pub by: String,
    pub asked_unix: u64,
}

/// Outcome of [`Store::drop_restored_queue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueDrop {
    /// On record, now or before: the next try lists and removes every letter.
    Asked(Box<MailboxPlane>),
    /// No hold of that restore lasts: letters in the queue may be new ones.
    NotHeld,
    /// Nothing went wrong yet, so there is nothing to give up letters for.
    NothingFailed,
}

impl Store {
    const STEPS_WHY_MOST: usize = 300;

    /// A try to carry out the steps ended with `why`. `None`: the plane changed since `seen`.
    pub fn note_restore_failure(
        &self,
        seen: &MailboxPlane,
        why: &str,
        now: u64,
    ) -> Result<Option<MailboxPlane>> {
        self.note_restore(seen, |r| {
            let before = r.failure.take();
            r.failure = Some(StepsFailure {
                why: plain(why, Self::STEPS_WHY_MOST),
                first_unix: before.as_ref().map_or(now, |f| f.first_unix),
                last_unix: now,
                times: before.map_or(0, |f| f.times).saturating_add(1),
            });
        })
    }

    /// **For the operator, never the tenant:** the steps of the restore `restored_at` fail, and all that
    /// waits in its queue is to go, listed like the rest. Said again it keeps who said it first. It
    /// doesn't end the hold: a VM that won't let its letters go needs another copy.
    pub fn drop_restored_queue(
        &self,
        project_id: &str,
        restored_at: u64,
        by: &str,
        now: u64,
    ) -> Result<QueueDrop> {
        let txn = self.db.begin_write()?;
        let plane = Self::plane_bound_in(&txn, project_id)?;
        let Some(mut plane) = plane.filter(MailboxPlane::in_restore) else {
            return Ok(QueueDrop::NotHeld);
        };
        match plane.restore.as_mut() {
            Some(r) if r.restored_at == restored_at => {
                if r.queue_dropped.is_some() {
                    return Ok(QueueDrop::Asked(Box::new(plane)));
                }
                if r.failure.is_none() {
                    return Ok(QueueDrop::NothingFailed);
                }
                r.queue_dropped = Some(QueueDropped {
                    by: plain(by, Self::RESTORE_WORD_MOST),
                    asked_unix: now,
                });
            }
            _ => return Ok(QueueDrop::NotHeld),
        }
        Self::put_plane_in(&txn, &plane)?;
        let said = entry(now, "operator", "restored queue dropped");
        Self::log_mailbox_change_in(&txn, &plane.mbx_id, said)?;
        txn.commit()?;
        Ok(QueueDrop::Asked(Box::new(plane)))
    }

    /// The whole queue was read after the hold, and nobody in it is parked. `None`: the plane changed
    /// since `seen`.
    pub fn mail_parked_cleared(
        &self,
        seen: &MailboxPlane,
        now: u64,
    ) -> Result<Option<MailboxPlane>> {
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::plane_as_seen_in(&txn, seen)? else {
            return Ok(None);
        };
        let through = plane.restore.as_mut().filter(|r| r.through_unix.is_some());
        let Some(r) = through else {
            return Ok(None);
        };
        r.parked_cleared_unix.get_or_insert(now);
        Self::put_plane_in(&txn, &plane)?;
        txn.commit()?;
        Ok(Some(plane))
    }
}
