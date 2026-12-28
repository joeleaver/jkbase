//! The backup item of a mail VM's data disk. Design: docs/managed-mailboxes-design.md §7 and
//! docs/disk-backups-design.md, "Mail disks".
//!
//! **No setting** (P0-MAIL-BAK-1): the item follows from the plane. One is made for every plane that
//! had a disk, whatever its state: off or revoked it keeps the disk, and so its copies. It is retired
//! in the transaction that drops the plane, or that deletes the project; nothing else ends it. It is
//! [`ItemKind::Mail`], so what turns an app's disk backups on and off, prices or bills them never sees it.
//!
//! **Named after `mbx_id`**, which is never used twice: a plane made anew has another item, and an old
//! one's copies are never taken for its own, though the disks have the same path.

use super::*;
use jkbase_backup::{ItemId, ItemKind};

/// How such an item's `what` begins.
pub const MAIL_DISK: &str = "mail-disk:";

/// What the item of the plane `mbx_id`'s disk is called.
pub fn mail_disk_what(mbx_id: &str) -> String {
    format!("{MAIL_DISK}{mbx_id}")
}

/// A mail disk that is to be copied.
#[derive(Debug, Clone)]
pub struct MailDisk {
    pub project: Project,
    pub mbx_id: String,
    pub item: ItemId,
}

/// Retire the item of the plane `mbx_id`, which `txn` drops.
pub(super) fn retire_in(
    txn: &redb::WriteTransaction,
    project_id: &str,
    mbx_id: &str,
) -> Result<()> {
    let what = mail_disk_what(mbx_id);
    let its = |i: &BackupItem| i.kind == ItemKind::Mail && i.what == what;
    backup_catalogue::retire_those(txn, project_id, its)?;
    Ok(())
}

impl Store {
    /// Every mail disk there is, each with its item, noted now if it had none: from then on its first
    /// copy is due. One that can't be read or noted is logged and left out, so it stops no other's.
    pub fn mail_disks(&self) -> Result<Vec<MailDisk>> {
        let mut out = Vec::new();
        for plane in self.list_mailbox_planes()? {
            if !plane.had_disk() {
                continue;
            }
            match self.mail_disk(&plane) {
                Ok(disk) => out.extend(disk),
                Err(e) => tracing::error!(project = %plane.project_id, error = %format!("{e:#}"),
                    "a mail disk can't be put down for its backup"),
            }
        }
        Ok(out)
    }

    fn mail_disk(&self, plane: &MailboxPlane) -> Result<Option<MailDisk>> {
        let Some(project) = self.get_project(&plane.project_id)? else {
            return Ok(None);
        };
        let what = mail_disk_what(&plane.mbx_id);
        let live = self.live_backup_items(&project)?;
        let item = match live.iter().find(|(_, i)| i.what == what) {
            Some((id, _)) => Some(*id),
            None => self.make_mail_disk_item(&plane.project_id, &plane.mbx_id, true)?,
        };
        Ok(item.map(|item| MailDisk {
            project,
            mbx_id: plane.mbx_id.clone(),
            item,
        }))
    }

    /// The item a copy of the plane `mbx_id`'s disk is about to be sent for; `None` if the plane is
    /// gone, or its project another's by now. From here on its end owes a retire note.
    pub fn mail_disk_item(&self, project_id: &str, mbx_id: &str) -> Result<Option<ItemId>> {
        self.make_mail_disk_item(project_id, mbx_id, false)
    }

    /// The plane is looked at in the same transaction: one dropped meanwhile gets no item, which
    /// nothing would retire.
    fn make_mail_disk_item(
        &self,
        project_id: &str,
        mbx_id: &str,
        noted: bool,
    ) -> Result<Option<ItemId>> {
        let txn = self.db.begin_write()?;
        let plane = Self::plane_bound_in(&txn, project_id)?;
        let Some(plane) = plane.filter(|p| p.mbx_id == mbx_id && p.had_disk()) else {
            return Ok(None);
        };
        let (kind, what) = (ItemKind::Mail, mail_disk_what(mbx_id));
        let generation = &plane.generation;
        let id = backup_catalogue::find_or_make(&txn, project_id, generation, kind, &what, noted)?;
        txn.commit()?;
        Ok(Some(id))
    }

    /// As [`Self::record_disk_copy`], for a mail disk: nobody is billed for it, so no figure is kept.
    pub fn record_mail_disk_copy(
        &self,
        item: &ItemId,
        record: SentObject,
        taken_unix: u64,
        main: CopyFile,
    ) -> Result<()> {
        let nightly = CopySchedule::Nightly;
        self.record_copy(item, record, taken_unix, None, nightly, Some(main), None)
    }
}
