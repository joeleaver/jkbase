//! The backup item of a mail VM's data disk. Design: docs/managed-mailboxes-design.md §7 and
//! docs/disk-backups-design.md, "Mail disks".
//!
//! **No setting** (P0-MAIL-BAK-1): the item follows from the plane. One is made for every plane that
//! had a disk, whatever its state: off or revoked it keeps the disk, and so its copies. It is retired
//! in the transaction that drops the plane, or that deletes the project; nothing else ends it. It is
//! [`ItemKind::Mail`], so what turns an app's disk backups on and off, prices or bills them never sees it.
//!
//! **Named after `mbx_id`**, which is never used twice: a plane made anew has another item, and an old
//! one's copies are never taken for its own, though the disks have the same path. An older server drops a
//! plane and knows nothing of its item: that is retired when a store is opened ([`retire_orphans`]).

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
    backup_catalogue::retire_in(txn, project_id, Which::Named(ItemKind::Mail, &what))?;
    Ok(())
}

/// Retire the items whose plane is gone, or another by now. Not one whose plane's row doesn't say which it
/// is. Returns how many. One that can't be is logged: that is no reason not to open the store.
pub(super) fn retire_orphans(txn: &redb::WriteTransaction) -> Result<usize> {
    #[derive(Deserialize)]
    struct Named {
        mbx_id: String,
    }
    let mut orphans = Vec::new();
    {
        let (items, planes) = (
            txn.open_table(BACKUP_ITEMS)?,
            txn.open_table(MAILBOX_PLANE)?,
        );
        for entry in items.iter()? {
            let (_, row) = entry?;
            let Ok(item) = serde_json::from_slice::<BackupItem>(row.value()) else {
                continue;
            };
            let Some(mbx_id) = item.what.strip_prefix(MAIL_DISK) else {
                continue;
            };
            if item.retired_unix.is_some() {
                continue;
            }
            let plane = planes.get(item.project_id.as_str())?;
            let its = match plane.map(|p| serde_json::from_slice::<Named>(p.value())) {
                Some(Ok(named)) => named.mbx_id == mbx_id,
                Some(Err(_)) => true,
                None => false,
            };
            if !its {
                orphans.push((item.project_id.clone(), mbx_id.to_string()));
            }
        }
    }
    let mut retired = 0;
    for (project_id, mbx_id) in orphans {
        match retire_in(txn, &project_id, &mbx_id) {
            Ok(()) => retired += 1,
            Err(e) => tracing::error!(project = %project_id, error = %format!("{e:#}"),
                "a deleted mail disk's backup can't be retired"),
        }
    }
    Ok(retired)
}

/// What of a mail disk's copies can be relied on ([`Store::fit_mail_copies`]).
#[derive(Debug, Default)]
pub struct FitMailCopies {
    /// The last one, checked or not.
    pub last: Option<BackupCopy>,
    /// The last one that was checked and passed.
    pub checked: Option<BackupCopy>,
    /// The newest was found bad.
    pub newest_bad: bool,
}

impl MailboxPlane {
    /// Its disk is half of one state and half of the next, so no copy of it may be made: it would be the
    /// newest, and taken for a good one. Every such state belongs in here: an upgrade, and a restore until
    /// its steps are done, as the letters its copy still holds may have been sent since. The row alone
    /// isn't enough for a restore: the host's mark beside the disk may know of one that the row doesn't.
    pub fn disk_in_between(&self) -> bool {
        self.in_upgrade() || self.in_restore()
    }
}

impl Store {
    /// The live item of the disk of `project`'s plane `mbx_id`, and of no plane before it; an error if it
    /// can't be read.
    pub fn mail_disk_row(
        &self,
        project: &Project,
        mbx_id: &str,
    ) -> Result<Option<(ItemId, BackupItem)>> {
        let what = mail_disk_what(mbx_id);
        let live = self.live_backup_items(project)?;
        let row = live.find(Which::Named(ItemKind::Mail, &what)).readable()?;
        Ok(row.map(|(id, row)| (id, row.clone())))
    }

    /// The copies of `item` neither found bad, nor gone, nor of a file that another copy says so of: an
    /// unchanged disk has many copies of one file, and the keeper checks one of them.
    pub fn fit_mail_copies(&self, item: &ItemId, now: u64) -> Result<FitMailCopies> {
        let mut all = self.list_backup_copies(item)?;
        all.retain(|c| !is_to_come(c.taken_unix, now));
        let file = |c: &BackupCopy| c.main.as_ref().map(|m| m.file_id.clone());
        let is_bad = |c: &BackupCopy| c.verdict.is_some_and(|v| !v.good);
        let lost = |c: &BackupCopy| c.absent.is_some_and(|a| a.why == Absence::FileMissing);
        let unfit = |of: &dyn Fn(&BackupCopy) -> bool| -> std::collections::HashSet<String> {
            all.iter().filter(|c| of(c)).filter_map(file).collect()
        };
        let (bad, gone) = (unfit(&is_bad), unfit(&lost));
        let names = |c: &BackupCopy, files: &std::collections::HashSet<String>| {
            file(c).is_some_and(|f| files.contains(&f))
        };
        let bad = |c: &BackupCopy| is_bad(c) || names(c, &bad);
        let fit = |c: &&BackupCopy| c.is_kept(now) && !bad(c) && !names(c, &gone);
        let newest = || all.iter().rev().filter(fit);
        Ok(FitMailCopies {
            last: newest().next().cloned(),
            checked: newest().find(|c| c.verdict.is_some()).cloned(),
            newest_bad: all.last().is_some_and(bad),
        })
    }

    /// Every mail disk there is, each with its item, noted now if it had none: from then on its first
    /// copy is due. One whose item can't be read is among them, for its copy to fail. One whose plane or
    /// project can't be, or that can't be noted, is logged and left out, so it stops no other's.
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
        let item = match live.find(Which::Named(ItemKind::Mail, &what)) {
            Found::One(id, _) | Found::Unread(id) => Some(id),
            Found::None => self.make_mail_disk_item(&plane.project_id, &plane.mbx_id, true)?,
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

    /// Make the row of `project_id`'s plane these bytes, as a newer or broken server would leave it; `None`
    /// drops it and nothing else, as one from before mail disks were copied does.
    #[cfg(any(test, feature = "test-support"))]
    pub fn plant_plane_row(&self, project_id: &str, row: Option<&[u8]>) {
        let txn = self.db.begin_write().unwrap();
        {
            let mut t = txn.open_table(MAILBOX_PLANE).unwrap();
            match row {
                Some(row) => t.insert(project_id, row).unwrap(),
                None => t.remove(project_id).unwrap(),
            };
        }
        txn.commit().unwrap();
    }
}
