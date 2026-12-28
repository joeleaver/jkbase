//! Managed mailboxes: the hold on a plane whose disk was put back from its off-server copy
//! (docs/managed-mailboxes-design.md §7), on the plane's row.
//!
//! **Nothing of a restored disk serves before the hold is through** (P0-MBX-RESTORE): the copy knows
//! app passwords revoked since, and holds letters that were sent long ago. While it lasts:
//! - the plane can't become `on`, which is what lets clients, deliveries, exports and an upgrade in;
//!   only [`Store::mail_restore_through`] opens it. It is `starting`, and its letters wait;
//! - nothing its VM submits is accepted (`mail_personal.rs`);
//! - no mailbox is purged, and none for [`Store::MAILBOX_KEPT_SECS`] after ([`Mailbox::kept_from`]).
//!
//! **A row can be of another time than the disk**, so it isn't the last word on whether there is a hold:
//! whoever finds a restored disk that isn't through says so again ([`Store::hold_restored_mail`]).

use super::mailbox_plane::entry;
use super::*;
use anyhow::ensure;

/// A letter that waited in the copy's queue, to be shown to the project's admin. The guest's words,
/// cut to a length and without control characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelledLetter {
    /// The VM's id of it.
    pub id: String,
    /// The outside addresses it doesn't go to any more.
    pub to: Vec<String>,
}

/// The last restore of a plane's disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restore {
    /// The host's clock in microseconds: also its name, and what the agent is told. Another for each
    /// restore, of the same copy too.
    pub restored_at: u64,
    /// When the copy was taken: what came or changed later isn't on the disk.
    pub taken_unix: u64,
    /// All is done and the plane was opened. `None`: the hold lasts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancelled: Vec<CancelledLetter>,
    /// Letters beyond those listed.
    #[serde(default)]
    pub cancelled_more: u64,
    /// The mailboxes the copy didn't have, by id: made again, empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remade: Vec<String>,
}

fn plain(said: &str) -> String {
    let plain = said.chars().filter(|c| !c.is_control());
    plain.take(Store::RESTORE_WORD_MOST).collect()
}

impl MailboxPlane {
    /// Whether its disk was restored and isn't fit to serve yet.
    pub fn in_restore(&self) -> bool {
        let r = self.restore.as_ref();
        r.is_some_and(|r| r.through_unix.is_none())
    }
}

impl Store {
    /// Letters listed of one restore, and the outside addresses of each. The plane's row is read at
    /// every `RCPT`.
    pub const CANCELLED_LISTED: usize = 200;
    const CANCELLED_TO: usize = 10;
    const RESTORE_WORD_MOST: usize = 100;

    /// The disk of the plane `mbx_id` is the one restored at `restored_at`, or is about to be, and
    /// isn't through. May be said again: what is listed of this restore stays. Any upgrade on record
    /// was of the disk before. `Err`, and nothing written, if `project_id` has no such plane.
    pub fn hold_restored_mail(
        &self,
        project_id: &str,
        mbx_id: &str,
        restored_at: u64,
        taken_unix: u64,
        now: u64,
    ) -> Result<MailboxPlane> {
        let txn = self.db.begin_write()?;
        let plane = Self::plane_bound_in(&txn, project_id)?.filter(|p| p.mbx_id == mbx_id);
        let Some(mut plane) = plane else {
            anyhow::bail!("{project_id} has no mailboxes {mbx_id}");
        };
        let same = plane
            .restore
            .take()
            .filter(|r| r.restored_at == restored_at);
        if same.as_ref().is_some_and(|r| r.through_unix.is_none()) && plane.upgrade.is_none() {
            plane.restore = same;
            return Ok(plane);
        }
        plane.restore = Some(Restore {
            through_unix: None,
            ..same.unwrap_or(Restore {
                restored_at,
                taken_unix,
                through_unix: None,
                cancelled: Vec::new(),
                cancelled_more: 0,
                remade: Vec::new(),
            })
        });
        plane.upgrade = None;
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
        Ok(plane)
    }

    /// List letters **before** they are cancelled: a kill in between lists them again, and never
    /// loses one. `None`: the plane changed since `seen`; then cancel nothing.
    pub fn list_cancelled_mail(
        &self,
        seen: &MailboxPlane,
        letters: &[CancelledLetter],
    ) -> Result<Option<MailboxPlane>> {
        self.note_restore(seen, |r| {
            for l in letters {
                let id = plain(&l.id);
                if r.cancelled.iter().any(|c| c.id == id) {
                    continue;
                }
                if r.cancelled.len() >= Self::CANCELLED_LISTED {
                    r.cancelled_more = r.cancelled_more.saturating_add(1);
                    continue;
                }
                let to = l.to.iter().take(Self::CANCELLED_TO);
                let to = to.map(|a| plain(a)).collect();
                r.cancelled.push(CancelledLetter { id, to });
            }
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
    fn note_restore(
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
    /// the plane is `on`. `None`: it changed since `seen`, and stays shut.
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
        }
        plane.go(PlaneState::On);
        Self::put_plane_in(&txn, &plane)?;
        {
            // Store and disk may both be from before an undelete, and then neither tells of it. Who
            // asks for it again has as long as after a deletion.
            let mut t = txn.open_table(MAILBOXES)?;
            for mut m in Self::mailbox_rows(&t, &plane.mbx_id)? {
                if m.known() && m.state == MailboxState::Deleted {
                    m.kept_from = Some(now);
                    Self::put_mailbox(&mut t, &plane.mbx_id, &m)?;
                }
            }
        }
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
