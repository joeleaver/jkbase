//! Managed mailboxes: the hold on a plane whose disk was put back from its off-server copy
//! (docs/managed-mailboxes-design.md §7), on the plane's row.
//!
//! **Nothing of a restored disk serves before the hold is through** (P0-MBX-RESTORE): the copy knows
//! app passwords revoked since, and holds letters that were sent long ago. While it lasts:
//! - the plane can't become `on`, which is what lets clients, deliveries, exports and an upgrade in;
//!   only [`Store::mail_restore_through`] opens it. It is `starting`, and its letters wait;
//! - nothing its VM submits is accepted (`mail_personal.rs`);
//! - no mailbox is purged, and none for [`Store::MAILBOX_KEPT_SECS`] after. Until then a deleted one
//!   can come back, however old the deletion ([`MailboxPlane::purge_due`]);
//! - mail that waits for it grows no older (`mailbox_age.rs`).
//!
//! **A row can be of another time than the disk**, so it isn't the last word on whether there is a hold:
//! whoever finds a restored disk that isn't through says so again ([`Store::hold_restored_mail`]). The
//! other way round it is: the row says "through" only after a file beside the disk does.

use super::mail_marketing::sha256_hex;
use super::mailbox_plane::entry;
use super::*;
use anyhow::ensure;
use std::collections::HashMap;

/// A letter that waited in the copy's queue, to be shown to the project's admin. The guest's words,
/// cut to a length and without control characters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelledLetter {
    /// The VM's id of it. One that had to be changed ends in `~` and a hash of the whole.
    pub id: String,
    /// The outside addresses it doesn't go to any more.
    pub to: Vec<String>,
    /// So many more than those in `to`.
    #[serde(default, skip_serializing_if = "none_more")]
    pub to_more: u64,
    /// Whose letter it was: the envelope's sender. `None` in a row from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// When its writer sent it, by the VM's word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_unix: Option<u64>,
    /// When it was listed, just before it was cancelled, by the host's clock. The store sets it;
    /// `None` in a row from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled_unix: Option<u64>,
}

fn none_more(n: &u64) -> bool {
    *n == 0
}

/// The last restore of a plane's disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restore {
    /// The host's clock in microseconds: also its name, and what the agent is told. Another for each
    /// restore, of the same copy too.
    pub restored_at: u64,
    /// When the copy was taken: what came or changed later isn't on the disk.
    pub taken_unix: u64,
    /// All is done and the plane was opened. `None`: the hold lasts. A deletion from before counts from
    /// then, as nobody can tell whether it was undone. By the clock that dates deletions: one that
    /// was ahead keeps mail for longer, and destroys none early.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancelled: Vec<CancelledLetter>,
    /// About so many letters beyond those listed: one that comes back after hundreds of others is
    /// counted again.
    #[serde(default)]
    pub cancelled_more: u64,
    /// The last of those, by a hash of the id: after a kill the last portion is listed again, and must
    /// not be counted twice. Empty once the hold is through.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancelled_marks: Vec<String>,
    /// The mailboxes the copy didn't have, by id: made again, empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remade: Vec<String>,
    /// While the hold lasts: why the steps didn't get through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<StepsFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_dropped: Option<QueueDropped>,
    /// Since when no letter of the queue has a parked recipient. `None` once the hold is through: there
    /// may be some. So also after an older server, which drops this field, and it is only asked again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_cleared_unix: Option<u64>,
}

impl Restore {
    /// Whether letters may wait that nothing but the host's clearing removes.
    pub fn may_have_parked(&self) -> bool {
        self.through_unix.is_some() && self.parked_cleared_unix.is_none()
    }
}

/// Outcome of [`Store::hold_restored_mail`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreHold {
    /// The hold lasts, whether it began now or before.
    Held(MailboxPlane),
    /// This very restore is through, and the plane has served since; nothing was written. What is left
    /// is the mark beside the disk. Never place a disk on this answer.
    Through(MailboxPlane),
}

pub(super) fn plain(said: &str, most: usize) -> String {
    let plain = said.chars().filter(|c| !c.is_control());
    plain.take(most).collect()
}

fn word(said: &str) -> String {
    plain(said, Store::RESTORE_WORD_MOST)
}

/// Two ids never become one by being cut.
fn plain_id(said: &str) -> String {
    let id = word(said);
    match id == said {
        true => id,
        false => format!("{id}~{}", &sha256_hex(said.as_bytes())[..16]),
    }
}

/// Of the whole id: 48 bits, among two portions.
fn mark(id: &str) -> String {
    sha256_hex(id.as_bytes())[..12].into()
}

/// What it takes on the plane's row.
fn size(l: &CancelledLetter) -> usize {
    serde_json::to_vec(l).map_or(usize::MAX, |l| l.len())
}

/// `listed` came again, as `l`, maybe for others too: the queue was dropped since, or a mailbox deleted.
/// Who can't be named, for the limits of a letter or of the `room` left, is counted: at least so many, as
/// nobody knows whom an earlier count meant. The same again changes nothing. The room left.
fn add_recipients(listed: &mut CancelledLetter, l: &CancelledLetter, room: usize) -> usize {
    let count = |l: &CancelledLetter| l.to_more.saturating_add(l.to.len() as u64);
    let (had, before) = (count(listed), size(listed));
    let mut unnamed = 0;
    for a in l.to.iter().map(|a| word(a)) {
        if listed.to.contains(&a) {
            continue;
        }
        if listed.to.len() >= Store::CANCELLED_TO {
            unnamed += 1;
            continue;
        }
        listed.to.push(a);
        if size(listed).saturating_sub(before) > room {
            listed.to.pop();
            unnamed += 1;
        }
    }
    let named = listed.to.len() as u64;
    let all = had.max(count(l)).max(named + unnamed);
    // Of a few bytes, whatever the room: `CANCELLED_LISTED` bounds how often.
    listed.to_more = all - named;
    room.saturating_sub(size(listed).saturating_sub(before))
}

impl Upgrade {
    /// What is left on record of it once its disk was replaced by a restored one: only what it kept on
    /// the host, which goes by this record when its time is over.
    fn after_restore(self, now: u64) -> Option<Self> {
        match self.step {
            UpgradeStep::WentBack => None,
            UpgradeStep::Kept => Some(self),
            // The disk of before may be the only good one until the restored one lies there.
            UpgradeStep::Asked | UpgradeStep::Copying | UpgradeStep::Trying | UpgradeStep::Back => {
                Some(Self {
                    step: UpgradeStep::Kept,
                    copy_ino: None,
                    kept_until_unix: Some(now.saturating_add(UPGRADE_COPY_KEPT_SECS)),
                    why: Some("cut short: the disk was restored from a copy".into()),
                    ..self
                })
            }
        }
    }
}

impl MailboxPlane {
    /// When `m`, one of its mailboxes, may be purged, and can no longer come back. `None`: it isn't
    /// deleted, or that can't be said before a restored disk is through.
    pub fn purge_unix(&self, m: &Mailbox) -> Option<u64> {
        let from = match &self.restore {
            Some(r) => m.deleted_unix?.max(r.through_unix?),
            None => m.deleted_unix?,
        };
        Some(from.saturating_add(Store::MAILBOX_KEPT_SECS))
    }

    /// Whether `m` is to be purged. The one rule for all: until then it can come back.
    pub fn purge_due(&self, m: &Mailbox, now: u64) -> bool {
        m.state == MailboxState::Deleted && self.purge_unix(m).is_some_and(|due| due <= now)
    }

    /// The `restored_at` of a new restore: `now_micros`, and above that of the last one, whatever the
    /// clock says. With the same number a restored disk would pass for one that is through.
    pub fn next_restored_at(&self, now_micros: u64) -> u64 {
        let last = self.restore.as_ref().map_or(0, |r| r.restored_at);
        now_micros.max(last.saturating_add(1))
    }

    /// Whether its disk was restored and isn't fit to serve yet.
    pub fn in_restore(&self) -> bool {
        let r = self.restore.as_ref();
        r.is_some_and(|r| r.through_unix.is_none())
    }
}

impl Store {
    /// Letters listed of one restore, the room they have together, and the outside addresses of each.
    /// The plane's row is read at every `RCPT`, other customers' too. No table of its own: an older
    /// server couldn't copy the store then, nor delete it with the project.
    pub const CANCELLED_LISTED: usize = 200;
    pub(super) const CANCELLED_BYTES: usize = 16 << 10;
    const CANCELLED_TO: usize = 10;
    /// Letters in one portion. As many as `jkbase_mail_admin::QUEUE_PORTION`.
    pub const CANCELLED_AT_ONCE: usize = 100;
    pub(super) const RESTORE_WORD_MOST: usize = 100;

    /// The disk of the plane `mbx_id` is the one restored at `restored_at`, or is about to be, and
    /// isn't through. May be said again: nothing changes then, and one that is through is never held
    /// anew, as an upgrade may have begun since. An upgrade on record was of the disk before: it is
    /// over. `Err`, and nothing written, if `project_id` has no such plane.
    pub fn hold_restored_mail(
        &self,
        project_id: &str,
        mbx_id: &str,
        restored_at: u64,
        taken_unix: u64,
        now: u64,
    ) -> Result<RestoreHold> {
        let txn = self.db.begin_write()?;
        let plane = Self::plane_bound_in(&txn, project_id)?.filter(|p| p.mbx_id == mbx_id);
        let Some(mut plane) = plane else {
            anyhow::bail!("{project_id} has no mailboxes {mbx_id}");
        };
        let same = plane.restore.as_ref();
        if let Some(r) = same.filter(|r| r.restored_at == restored_at) {
            return Ok(match r.through_unix {
                None => RestoreHold::Held(plane),
                Some(_) => RestoreHold::Through(plane),
            });
        }
        plane.restore = Some(Restore {
            restored_at,
            taken_unix,
            through_unix: None,
            cancelled: Vec::new(),
            cancelled_more: 0,
            cancelled_marks: Vec::new(),
            remade: Vec::new(),
            failure: None,
            queue_dropped: None,
            parked_cleared_unix: None,
        });
        plane.upgrade = plane.upgrade.take().and_then(|u| u.after_restore(now));
        // An empty disk must never take its place.
        (plane.vm_recorded, plane.disk_made) = (true, true);
        plane.go(match plane.state {
            PlaneState::On | PlaneState::Upgrading | PlaneState::Failed => PlaneState::Starting,
            // `Unknown` can't be written.
            s @ (PlaneState::Off
            | PlaneState::Starting
            | PlaneState::Revoked
            | PlaneState::Unknown) => s,
        });
        Self::put_plane_in(&txn, &plane)?;
        Self::log_mailbox_change_in(&txn, mbx_id, entry(now, "operator", "restore"))?;
        txn.commit()?;
        Ok(RestoreHold::Held(plane))
    }

    /// The restore `restored_at` was given up before its disk was in place: the one from before stays, and
    /// needs no steps. The row may still hold an earlier run of it that was cut short too. Nothing if it
    /// holds a later one, or none.
    pub fn give_up_mail_restore(
        &self,
        project_id: &str,
        mbx_id: &str,
        restored_at: u64,
        now: u64,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        let plane = Self::plane_bound_in(&txn, project_id)?.filter(|p| p.mbx_id == mbx_id);
        let up_to =
            |p: &MailboxPlane| (p.restore.as_ref()).is_some_and(|r| r.restored_at <= restored_at);
        let Some(mut plane) = plane.filter(|p| p.in_restore() && up_to(p)) else {
            return Ok(());
        };
        plane.restore = None;
        plane.go(plane.state);
        Self::put_plane_in(&txn, &plane)?;
        Self::log_mailbox_change_in(&txn, mbx_id, entry(now, "operator", "restore given up"))?;
        txn.commit()?;
        Ok(())
    }

    /// List a portion of the letters, **before** any of it is cancelled; the next one only when this
    /// one is gone from the queue. So after a kill the last portion alone can come again, in one or
    /// two, and each letter is in the list, with the `now` it first came, or counted in
    /// `cancelled_more`, there once unless hundreds of others came between. One that comes
    /// again for more people is listed for them too.
    /// `None`: the plane changed since `seen`; then cancel nothing.
    pub fn list_cancelled_mail(
        &self,
        seen: &MailboxPlane,
        letters: &[CancelledLetter],
        now: u64,
    ) -> Result<Option<MailboxPlane>> {
        ensure!(
            letters.len() <= Self::CANCELLED_AT_ONCE,
            "{} letters at once are too many to tell again",
            letters.len()
        );
        self.note_restore(seen, |r| {
            let mut at: HashMap<String, usize> = HashMap::new();
            at.extend(
                r.cancelled
                    .iter()
                    .enumerate()
                    .map(|(n, c)| (c.id.clone(), n)),
            );
            let has: usize = r.cancelled.iter().map(size).sum();
            let mut room = Self::CANCELLED_BYTES.saturating_sub(has);
            for l in letters {
                let (id, mark) = (plain_id(&l.id), mark(&l.id));
                if let Some(n) = at.get(&id) {
                    room = add_recipients(&mut r.cancelled[*n], l, room);
                    continue;
                }
                // It moves to the end: one that the VM won't let go comes in portion after portion.
                if let Some(at) = r.cancelled_marks.iter().position(|m| *m == mark) {
                    r.cancelled_marks[at..].rotate_left(1);
                    continue;
                }
                let to = l.to.iter().take(Self::CANCELLED_TO);
                let cut = l.to.len().saturating_sub(Self::CANCELLED_TO) as u64;
                let l = CancelledLetter {
                    id: id.clone(),
                    to: to.map(|a| word(a)).collect(),
                    to_more: l.to_more.saturating_add(cut),
                    from: l.from.as_deref().map(word),
                    queued_unix: l.queued_unix,
                    cancelled_unix: Some(now),
                };
                if r.cancelled.len() >= Self::CANCELLED_LISTED || size(&l) > room {
                    r.cancelled_more = r.cancelled_more.saturating_add(1);
                    r.cancelled_marks.push(mark);
                    continue;
                }
                at.insert(id, r.cancelled.len());
                room -= size(&l);
                r.cancelled.push(l);
            }
            let old = r.cancelled_marks.len();
            let old = old.saturating_sub(2 * Self::CANCELLED_AT_ONCE);
            r.cancelled_marks.drain(..old);
        })
    }

    /// These mailboxes had no account on the restored disk and got an empty one. `None` as above.
    pub fn list_remade_mailboxes(
        &self,
        seen: &MailboxPlane,
        ids: &[String],
    ) -> Result<Option<MailboxPlane>> {
        self.note_restore(seen, |r| {
            for id in ids {
                if !r.remade.contains(id) && r.remade.len() < Self::MAX_MAILBOXES_CEILING {
                    r.remade.push(id.clone());
                }
            }
        })
    }

    /// Not a change of state: whoever works on the plane goes on.
    pub(super) fn note_restore(
        &self,
        seen: &MailboxPlane,
        note: impl FnOnce(&mut Restore),
    ) -> Result<Option<MailboxPlane>> {
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::held_as_seen_in(&txn, seen)? else {
            return Ok(None);
        };
        if let Some(r) = plane.restore.as_mut() {
            note(r);
        }
        Self::put_plane_in(&txn, &plane)?;
        txn.commit()?;
        Ok(Some(plane))
    }

    /// The after-restore command ran, nobody gets in who shouldn't, and no letter for outside waits:
    /// the plane is `on`. `None`: it changed since `seen`, and stays shut. Store and disk may both be
    /// from before an undelete, and then neither tells of it: who asks for it again has as long from
    /// `now` as after a deletion ([`MailboxPlane::purge_unix`]).
    pub fn mail_restore_through(
        &self,
        seen: &MailboxPlane,
        now: u64,
    ) -> Result<Option<MailboxPlane>> {
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::held_as_seen_in(&txn, seen)? else {
            return Ok(None);
        };
        ensure!(
            plane.state == PlaneState::Starting,
            "the restored mailboxes of {} are {:?}",
            plane.project_id,
            plane.state
        );
        if let Some(r) = plane.restore.as_mut() {
            r.through_unix = Some(now);
            r.cancelled_marks = Vec::new();
            r.failure = None;
        }
        plane.go(PlaneState::On);
        Self::put_plane_in(&txn, &plane)?;
        txn.commit()?;
        Ok(Some(plane))
    }

    /// The plane as `seen`, in the hold that was seen: a second restore is another.
    fn held_as_seen_in(
        txn: &redb::WriteTransaction,
        seen: &MailboxPlane,
    ) -> Result<Option<MailboxPlane>> {
        let named = |p: &MailboxPlane| p.restore.as_ref().map(|r| r.restored_at);
        let plane = Self::plane_as_seen_in(txn, seen)?;
        Ok(plane.filter(|p| p.in_restore() && named(p) == named(seen)))
    }
}
