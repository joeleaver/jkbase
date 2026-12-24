//! Whether a project's data disk is backed up, and what it is billed on. Design:
//! docs/disk-backups-design.md, "Turning it on, and billing".
//!
//! **The setting is the catalogue item itself** (P0-DISK-1): on is a live Disk item of the
//! project's present incarnation, off is none. So the two can't disagree, whatever crashes; a
//! delete turns it off in its own transaction and a re-registered slug starts off; and a server
//! from before disk backups keeps it through a rollback, delete included, as it does any item. A
//! field in the project's row would be dropped by such a server's next write, and a table of its
//! own would stop its copies of the control store.
//!
//! Turned on again it is a **new item**: copies that arrive for a retired one raise an alert.

use super::*;
use anyhow::ensure;
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::disk_backup::BilledSpan;

/// What [`Store::set_disk_backup`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskBackupChange {
    None,
    TurnedOn,
    TurnedOff,
}

fn live_in(
    txn: &redb::WriteTransaction,
    project_id: &str,
    generation: &str,
) -> Result<Option<(ItemId, BackupItem)>> {
    ensure!(
        db_incarnation::current_generation(txn, project_id)?.as_deref() == Some(generation),
        "project {project_id} was deleted or re-registered meanwhile"
    );
    for id in backup_catalogue::project_items(txn, project_id)? {
        let row = backup_catalogue::read_item(&txn.open_table(BACKUP_ITEMS)?, &id)?;
        if let Some(row) = row
            && is_live_disk(&row, generation)
        {
            return Ok(Some((id, row)));
        }
    }
    Ok(None)
}

fn is_live_disk(row: &BackupItem, generation: &str) -> bool {
    row.kind == ItemKind::Disk && row.retired_unix.is_none() && row.project_generation == generation
}

impl Store {
    /// Turn the disk backups of `project_id`, incarnation `generation`, on or off. Refused if the
    /// project isn't that incarnation any more: it may be another tenant's. Off retires the item,
    /// so its copies go.
    pub fn set_disk_backup(
        &self,
        project_id: &str,
        generation: &str,
        on: bool,
    ) -> Result<DiskBackupChange> {
        let txn = self.db.begin_write()?;
        let live = live_in(&txn, project_id, generation)?.is_some();
        let change = match (live, on) {
            (false, true) => {
                let what = format!("data-disk:{}", projects::mint_generation());
                let kind = ItemKind::Disk;
                // Only noted: until a copy starts nothing off-host names it, so no note is owed.
                backup_catalogue::find_or_make(&txn, project_id, generation, kind, &what, true)?;
                DiskBackupChange::TurnedOn
            }
            (true, false) => {
                backup_catalogue::retire_in(&txn, project_id, Some(ItemKind::Disk))?;
                DiskBackupChange::TurnedOff
            }
            _ => return Ok(DiskBackupChange::None),
        };
        txn.commit()?;
        Ok(change)
    }

    /// Since when `project`'s disk backups are on; `None` while off.
    pub fn disk_backup_since(&self, project: &Project) -> Result<Option<u64>> {
        let items = self.live_backup_items(project)?;
        let disk = items.iter().find(|(_, i)| i.kind == ItemKind::Disk);
        Ok(disk.map(|(_, i)| i.created_unix))
    }

    /// The item a copy of `project_id`'s disk is about to be sent for, `None` while its backups are
    /// off. From here on turning them off owes a retire note.
    pub fn disk_backup_item(&self, project_id: &str, generation: &str) -> Result<Option<ItemId>> {
        let txn = self.db.begin_write()?;
        let Some((id, mut row)) = live_in(&txn, project_id, generation)? else {
            return Ok(None);
        };
        if std::mem::take(&mut row.noted) {
            txn.open_table(BACKUP_ITEMS)?
                .insert(id.to_hex().as_str(), serde_json::to_vec(&row)?.as_slice())?;
            txn.commit()?;
        }
        Ok(Some(id))
    }

    /// As [`Self::record_backup_copy`], for a disk's copy: its image is the file `main`, and the
    /// disk took up `billed_bytes` by the host's file system.
    pub fn record_disk_copy(
        &self,
        item: &ItemId,
        record: SentObject,
        taken_unix: u64,
        main: CopyFile,
        billed_bytes: u64,
    ) -> Result<()> {
        let (nightly, bytes) = (CopySchedule::Nightly, Some(billed_bytes));
        self.record_copy(item, record, taken_unix, None, nightly, Some(main), bytes)
    }

    /// What `project`'s disk backups are billed on, up to `now`: each copy's figure from when it
    /// was sent until the next one was, or its item was retired. A copy without a figure (an older
    /// server's write drops it) leaves the one before standing.
    pub fn disk_billed(&self, project: &Project, now: u64) -> Result<Vec<BilledSpan>> {
        let mut spans = Vec::new();
        for (id, row) in self.list_backup_items(&project.id)? {
            if row.kind != ItemKind::Disk
                || Some(&row.project_generation) != project.generation.as_ref()
            {
                continue;
            }
            let end = row.retired_unix.unwrap_or(now).min(now);
            let copies = self.list_backup_copies(&id)?.into_iter();
            let mut billed: Vec<_> = copies
                .filter_map(|c| Some((c.sent_unix, c.billed_bytes?)))
                .filter(|(sent, _)| *sent < end)
                .collect();
            billed.sort_unstable();
            for (n, &(from, bytes)) in billed.iter().enumerate() {
                let until = billed.get(n + 1).map_or(end, |next| next.0);
                spans.push(BilledSpan { bytes, from, until });
            }
        }
        Ok(spans)
    }
}
