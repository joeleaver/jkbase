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
use jkbase_common::backup::LATE_AFTER_SECS;
use jkbase_common::disk_backup::{BilledSpan, DiskAttempt, FIRST_MICRO_USD_PER_GB_MONTH, PRICING};

/// How a Disk item's `what` begins.
pub(super) const DATA_DISK: &str = "data-disk:";

/// How long the nightly bucket locks a copy.
const LOCK_DAYS: u64 = 30;

/// What [`Store::set_disk_backup`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskBackupChange {
    None,
    TurnedOn,
    TurnedOff,
    /// Refused: the price named isn't the one it is on at or, while off, today's.
    OtherPrice,
}

/// Backups that are on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskBackupOn {
    pub since_unix: u64,
    /// What the owner agreed to.
    pub micro_usd_per_gb_month: u64,
    pub last_attempt: Option<DiskAttempt>,
}

/// An error if there is one, or may be, that can't be read: a second would be paid for twice.
fn live_in(
    txn: &redb::WriteTransaction,
    project_id: &str,
    generation: &str,
) -> Result<Option<(ItemId, BackupItem)>> {
    ensure!(
        db_incarnation::current_generation(txn, project_id)?.as_deref() == Some(generation),
        "project {project_id} was deleted or re-registered meanwhile"
    );
    let live = catalogue_read::items_in(txn, project_id)?.live(Some(generation));
    let disk = live.disk().readable()?;
    Ok(disk.map(|(id, row)| (id, row.clone())))
}

impl Store {
    /// Turn the disk backups of `project_id`, incarnation `generation`, on at the price `on` that
    /// the owner agreed to, or off (`None`). An error if the project isn't that incarnation any
    /// more: it may be another tenant's. The price is compared in the same transaction, so an off
    /// that lands first can't make an "on" that changes nothing start one at a price nobody saw.
    /// Off retires the item, so its copies go.
    pub fn set_disk_backup(
        &self,
        project_id: &str,
        generation: &str,
        on: Option<u64>,
    ) -> Result<DiskBackupChange> {
        let txn = self.db.begin_write()?;
        let live = live_in(&txn, project_id, generation)?;
        let change = match (live, on) {
            (Some((_, row)), Some(price)) if price != row.disk_price() => {
                return Ok(DiskBackupChange::OtherPrice);
            }
            (None, Some(price)) if price != PRICING.micro_usd_per_gb_month => {
                return Ok(DiskBackupChange::OtherPrice);
            }
            (None, Some(price)) => {
                let what = format!("{DATA_DISK}{}", projects::mint_generation());
                let kind = ItemKind::Disk;
                // Only noted: until a copy starts nothing off-host names it, so no note is owed.
                let id = backup_catalogue::find_or_make(
                    &txn, project_id, generation, kind, &what, true,
                )?;
                let mut items = txn.open_table(BACKUP_ITEMS)?;
                let mut row = backup_catalogue::read_item(&items, &id)?.context("just made")?;
                row.agreed_micro_usd_per_gb_month = Some(price);
                items.insert(id.to_hex().as_str(), serde_json::to_vec(&row)?.as_slice())?;
                DiskBackupChange::TurnedOn
            }
            (Some(_), None) => {
                backup_catalogue::retire_in(&txn, project_id, Which::Kind(ItemKind::Disk))?;
                DiskBackupChange::TurnedOff
            }
            _ => return Ok(DiskBackupChange::None),
        };
        txn.commit()?;
        Ok(change)
    }

    /// `project`'s disk backups, if they are on; an error if that can't be told.
    pub fn disk_backup_on(&self, project: &Project) -> Result<Option<DiskBackupOn>> {
        let items = self.live_backup_items(project)?;
        let disk = items.disk().readable()?;
        Ok(disk.map(|(_, i)| DiskBackupOn {
            since_unix: i.created_unix,
            micro_usd_per_gb_month: i.disk_price(),
            last_attempt: i.last_attempt,
        }))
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

    /// Keep how the last try at `item`'s copy ended, an app's disk's or a mail disk's. Nothing to keep once
    /// it is retired.
    pub fn note_disk_attempt(&self, item: &ItemId, attempt: DiskAttempt) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut items = txn.open_table(BACKUP_ITEMS)?;
            let row = backup_catalogue::read_item(&items, item)?;
            let live = |r: &BackupItem| {
                matches!(r.kind, ItemKind::Disk | ItemKind::Mail) && r.retired_unix.is_none()
            };
            let Some(mut row) = row.filter(live) else {
                return Ok(());
            };
            row.last_attempt = Some(attempt);
            items.insert(item.to_hex().as_str(), serde_json::to_vec(&row)?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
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

    /// `item`'s last copy, `None` if it can't be relied on: found bad, or not there, or another copy
    /// of the item says so of the file it names. An unchanged disk has many copies of one file, and the
    /// keeper checks one of them, by then maybe not the last. An older copy that itself is gone says
    /// nothing of the file: that went on with the newer ones.
    pub fn fit_disk_copy(&self, item: &ItemId, now: u64) -> Result<Option<BackupCopy>> {
        let last = self.latest_backup_copy(item, Some(CopySchedule::Nightly), now)?;
        let Some(last) = last.filter(|c| c.unfit_since().is_none()) else {
            return Ok(None);
        };
        let Some(file) = last.main.as_ref().map(|m| &m.file_id) else {
            return Ok(Some(last));
        };
        let unfit = |c: &BackupCopy| {
            c.main.as_ref().is_some_and(|m| m.file_id == *file)
                && (c.verdict.is_some_and(|v| !v.good)
                    || c.absent.is_some_and(|a| a.why == Absence::FileMissing))
        };
        let known = self.list_backup_copies(item)?.iter().any(unfit);
        Ok((!known).then_some(last))
    }

    /// What `project`'s disk backups are billed on, up to `now`: each copy's figure, at the price
    /// its item was agreed at, from when it was sent until the next was, the turn-off, or
    /// [`LATE_AFTER_SECS`] later, whichever comes first. Oldest first, never overlapping.
    ///
    /// - **All or an error**: with an item or copy that can't be read the figure is unknown, not lower.
    /// - **Nights without a copy aren't billed**, whatever stopped them: that limit is when the
    ///   rest of the code calls a copy late.
    /// - **Nor is a copy found bad or lost** ([`BackupCopy::is_billable`]), and the one before it
    ///   isn't billed for its night either. One that is good again is. So figures already shown can
    ///   change, a past month's too.
    /// - A copy without a figure (an older server's write drops it) leaves the one before standing,
    ///   within its limit.
    /// - **A wrong clock is only partly caught** (P0-DISK-2): nothing before the recorded turn-on;
    ///   nothing after the turn-off, nor after the last copy if the turn-off's own time can't be
    ///   believed; and only one item is ever on, so one ends where the next begins.
    /// - Accepted: a clock wrong by days can bill up to [`LATE_AFTER_SECS`] too much for each
    ///   stretch it was wrong: copies or a turn-off dated ahead, once those dates have passed; a
    ///   turn-on and first copy dated behind, before the real turn-on.
    /// - Accepted: turned on before the nightly copy and off after it, every day, this bills
    ///   minutes for copies that are kept a month. The daily limit on copies bounds what that costs
    ///   us.
    pub fn disk_billed(&self, project: &Project, now: u64) -> Result<Vec<BilledSpan>> {
        let generation = project.generation.as_deref();
        let all = catalogue_read::items_in(&self.db.begin_read()?, &project.id)?;
        if let Some(u) = all.unread.iter().find(|u| u.may_bill(generation)) {
            anyhow::bail!("the row of backup item {} can't be read", u.id);
        }
        let mut items = Vec::new();
        for (id, row) in all.read {
            let ours =
                row.kind == ItemKind::Disk && Some(row.project_generation.as_str()) == generation;
            // Off before it was on: its times say nothing, so they mustn't cut another's either.
            if ours && row.retired_unix.is_none_or(|off| off > row.created_unix) {
                items.push((self.list_backup_copies(&id)?, row));
            }
        }
        // The live one is the last there was, whatever the clock said when it was made.
        items.sort_by_key(|(_, row)| (row.retired_unix.is_none(), row.created_unix));
        let (mut spans, mut next_on) = (Vec::new(), u64::MAX);
        for (copies, row) in items.iter_mut().rev() {
            copies.sort_by_key(|c| c.sent_unix);
            item_billed(row, copies, now, next_on, &mut spans);
            next_on = next_on.min(row.created_unix);
        }
        spans.reverse();
        Ok(spans)
    }
}

/// [`Store::disk_billed`] of one item, whose `copies` are in the order they were sent, up to
/// `next_on`; newest first.
fn item_billed(
    row: &BackupItem,
    copies: &[BackupCopy],
    now: u64,
    next_on: u64,
    spans: &mut Vec<BilledSpan>,
) {
    let Some(last) = copies.iter().map(|c| c.sent_unix).rfind(|t| *t <= now) else {
        return;
    };
    let off = match row.retired_unix {
        None => now,
        // The clock was ahead then, or copies had stopped long before: which, nothing says later.
        Some(off) if is_to_come(off, now) || off.saturating_sub(last) > LATE_AFTER_SECS => last,
        Some(off) => off.min(now),
    };
    let mut end = off.min(next_on);
    for c in copies.iter().rev() {
        let billable = c.is_billable();
        if billable && let Some(bytes) = c.billed_bytes {
            let from = c.sent_unix.max(row.created_unix);
            let until = end.min(c.sent_unix.saturating_add(LATE_AFTER_SECS));
            if from < until {
                spans.push(BilledSpan {
                    bytes,
                    micro_usd_per_gb_month: row.disk_price(),
                    from,
                    until,
                });
            }
        }
        if !billable || c.billed_bytes.is_some() {
            end = end.min(c.sent_unix);
        }
    }
}

impl BackupItem {
    /// What a Disk item's owner agreed to pay; the first price there was if the row doesn't say,
    /// never a later one they may not have seen.
    pub fn disk_price(&self) -> u64 {
        self.agreed_micro_usd_per_gb_month
            .unwrap_or(FIRST_MICRO_USD_PER_GB_MONTH)
    }
}

impl BackupCopy {
    /// Neither found bad, nor missing while its lock should have held it. Once that has run out the
    /// keeper deletes copies as it should, and what they were billed stands.
    fn is_billable(&self) -> bool {
        // The lock runs from the upload's start, which a day covers.
        let locked_until = self.sent_unix.saturating_add((LOCK_DAYS - 1) * DAY_SECS);
        self.verdict.is_none_or(|v| v.good)
            && self.absent.is_none_or(|a| a.since_unix >= locked_until)
    }
}
