//! The off-host backup catalogue: what each random [`ItemId`] is, which copies of it were sent,
//! and which items are retired. Design: docs/cold-storage-tier-design.md, "What is backed up"
//! and "The life of a copy".
//!
//! Remotely an item is only a number; this is the one place that maps it back to a project, and
//! it travels off-host only inside the control-store backup (encrypted to the keeper and the
//! recovery key). It outlives the project: a retired item's copies are still restorable until
//! the keeper lets them go.
//!
//! - **One incarnation per item** (P0-CAT-1). An item names the project generation it was made
//!   for, and [`Store::backup_item`] makes or finds one only while the project is registered
//!   under that generation, in the same transaction. A delete retires every item in the
//!   transaction that removes the row, so an item can't be made for a deleted project, nor
//!   outlive its delete un-retired, but for one that can't be read (`catalogue_read`); a
//!   recreated slug gets new items. A database's item also
//!   names its DB incarnation (P0-CAT-2, `db_incarnation`): only [`Store::db_backup_item`]
//!   makes one, and a dropped database is retired in the drop's own transaction.
//! - **Missing copies never mean deleted; only a retire note does.** Retiring queues the item
//!   in `BACKUP_RETIRE_PENDING`; the backup job writes the note off-host and then marks it sent,
//!   so a crash in between only sends the note again.
//!   An item only noted as due ([`Store::note_backup_item`]) is unknown off-host: the delete
//!   removes it, so a tenant's empty projects, made and deleted, cost no uploads. Its first copy
//!   makes it a full item before anything is sent, so one cut off anywhere still gets its note.
//! - **A row that can't be read costs its own thing alone** (P0-CAT-3, `catalogue_read`).
//! - **Copies are bounded per tenant** ([`Store::may_send_backup_copy`]), counted by when they
//!   were sent: sent copies are locked for 30 days in Compliance mode, so an on-demand loop
//!   would otherwise be cost nobody can undo. A disk's counts from the start of its upload
//!   ([`Store::begin_backup_upload`]): its owner can have it given up halfway.
//! - **A time still to come says nothing** ([`is_to_come`]): rows written while the clock was
//!   ahead put off no copy and use up no allowance once it is right. A correction so buys at
//!   most one more day's copies; counting those rows would stop all copies till their day came.

use super::*;
use jkbase_backup::{ItemId, ItemKind, OwnerId};
use jkbase_common::backup::{LATE_AFTER_SECS, OutOfTime};
use jkbase_common::disk_backup::DiskAttempt;

/// A remote object, exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentObject {
    pub name: String,
    pub version_id: String,
}

/// One backed-up thing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupItem {
    pub project_id: String,
    /// The incarnation this item belongs to ([`Project::generation`]).
    pub project_generation: String,
    /// The owner when the item was made: copy limits are per tenant, so deleting and recreating
    /// a project doesn't reset them.
    pub tenant_id: Option<String>,
    pub kind: ItemKind,
    /// Which one of the project's things of this kind; for a database, `managed-db:` and its
    /// incarnation.
    pub what: String,
    pub created_unix: u64,
    /// Set once, when the project (or this thing) is deleted. Never cleared.
    pub retired_unix: Option<u64>,
    /// The retire note, once it is off-host.
    pub retire_note: Option<SentObject>,
    /// Only noted as due: no copy was ever started, so nothing off-host names it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub noted: bool,
    /// Nightly copies dropped since the last finished one ([`Store::note_copy_out_of_time`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_of_time: Option<OutOfTime>,
    /// A Disk item: the price its owner agreed to ([`Self::disk_price`]). An older server's rewrite
    /// drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agreed_micro_usd_per_gb_month: Option<u64>,
    /// A disk's item, an app's or a mail VM's: its copy's last try ([`Store::note_disk_attempt`]).
    /// An older server's rewrite
    /// drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt: Option<DiskAttempt>,
}

/// One copy sent: its record, exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupCopy {
    pub item: ItemId,
    pub record: SentObject,
    /// When the data was taken (what the record says), unix seconds.
    pub taken_unix: u64,
    pub sent_unix: u64,
    /// The object-index sequence a Files copy holds: what a good verdict confirms. Always
    /// `Some` for Files, `None` for every other kind.
    #[serde(default)]
    pub index_seq: Option<u64>,
    #[serde(default)]
    pub schedule: CopySchedule,
    /// A Files copy's index file, or a database's backup. The record names it too, but the host
    /// can't open records: with this and the project's data key, a hand restore needs no recovery
    /// key; with the recovery key, it is what the record is held to. `None` in rows from before it
    /// was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<CopyFile>,
    /// The keeper's last verdict on this copy.
    #[serde(default)]
    pub verdict: Option<CopyVerdict>,
    /// The first of the reports in a row that left a good copy out and couldn't see everything
    /// ([`still_good`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doubt_unix: Option<u64>,
    /// Since when, by the keeper's reports, it is not there whole, or may not be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absent: Option<CopyAbsent>,
    /// A Disk copy: what the disk took up then, which it is billed on ([`Store::disk_billed`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billed_bytes: Option<u64>,
}

/// One sealed off-host file, exactly, as its copy record names it but for its key, which is
/// secret and derives from the project's data key and `file_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyFile {
    pub file_id: String,
    pub version_id: String,
    pub sealed_size: u64,
    pub sealed_sha256: String,
    pub inner_size: u64,
    pub encoding: String,
    pub data_size: u64,
    pub data_sha256: String,
}

/// Which run sent a copy. Hourly copies sit in their own short-lock bucket and are never
/// checked, so only Nightly ones may confirm anything.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CopySchedule {
    #[default]
    Nightly,
    Hourly,
}

/// What the keeper found when it checked a copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyVerdict {
    pub good: bool,
    pub checked_unix: u64,
}

/// How long the hourly bucket keeps a copy. Its row here outlives it.
pub const HOURLY_LOCK_DAYS: u64 = 2;

/// See [`Store::nightly_age`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NightlyAge {
    /// When the last one still there was finished, or when its first was due if all have gone;
    /// `None` if there never was one.
    pub last_unix: Option<u64>,
    /// `last_unix`, or when its first was due. May be later than now if the clock was set back.
    pub since_unix: u64,
    /// That is [`LATE_AFTER_SECS`] ago or more, or says nothing.
    pub late: bool,
}

pub(super) const DAY_SECS: u64 = 24 * 60 * 60;
/// How far ahead of now a recorded time may be and still be believed: more than a clock kept by
/// NTP is ever corrected by.
pub(super) const CLOCK_SLACK_SECS: u64 = 10 * 60;

/// Whether `unix`, recorded as past, is still to come at `now`: the clock was ahead when it was
/// written, so it says nothing about how long ago that was.
pub fn is_to_come(unix: u64, now: u64) -> bool {
    unix > now.saturating_add(CLOCK_SLACK_SECS)
}

pub(super) fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn by_project_key(project_id: &str, item: &ItemId) -> String {
    format!("{project_id}:{item}")
}

fn copy_key(item: &ItemId, taken_unix: u64, record: &str) -> String {
    format!("{item}:{taken_unix:020}:{record}")
}

/// Index copies recorded before [`BACKUP_COPIES_BY_RECORD`] existed (at open). Returns how many.
pub(super) fn backfill_copies_by_record(txn: &redb::WriteTransaction) -> Result<usize> {
    let copies = txn.open_table(BACKUP_COPIES)?;
    let mut by_record = txn.open_table(BACKUP_COPIES_BY_RECORD)?;
    let mut added = 0;
    for entry in copies.iter()? {
        let (k, _) = entry?;
        // By its key ([`copy_key`]): a row that can't be read is indexed like any other.
        let Some(record) = k.value().splitn(3, ':').nth(2) else {
            tracing::error!(key = %k.value(), "a backup copy's key can't be read");
            continue;
        };
        if by_record.get(record)?.is_none() {
            by_record.insert(record, k.value().as_bytes())?;
            added += 1;
        }
    }
    Ok(added)
}

/// What a database item is called: one per incarnation, so a new database is a new item.
pub fn db_item_what(incarnation: &str) -> String {
    format!("managed-db:{incarnation}")
}

pub(super) fn read_item(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    id: &ItemId,
) -> Result<Option<BackupItem>> {
    match table.get(id.to_hex().as_str())? {
        Some(v) => Ok(Some(serde_json::from_slice(v.value()).with_context(
            || format!("the row of backup item {id} can't be read"),
        )?)),
        None => Ok(None),
    }
}

/// The ids of `project_id`'s items, any incarnation. Each is in its entry twice.
pub(super) fn project_items(txn: &impl ReadTxn, project_id: &str) -> Result<Vec<ItemId>> {
    let index = txn.read_table(BACKUP_ITEMS_BY_PROJECT)?;
    let (lo, hi) = (format!("{project_id}:"), format!("{project_id};"));
    let mut out = Vec::new();
    for entry in index.range(lo.as_str()..hi.as_str())? {
        let (k, v) = entry?;
        let by_value = std::str::from_utf8(v.value()).ok();
        let by_key = k.value().strip_prefix(lo.as_str());
        let mut ids = [by_value, by_key].into_iter().flatten();
        match ids.find_map(|id| ItemId::from_hex(id).ok()) {
            Some(id) => out.push(id),
            None => tracing::error!(key = %k.value(), "a project's backup item can't be told"),
        }
    }
    Ok(out)
}

/// Retire `project_id`'s live items that are `which` inside `txn`, queueing their retire notes; one
/// only [`BackupItem::noted`] is removed instead. Returns how many were retired. Called by the
/// delete transactions and [`Store::record_db_dropped`].
///
/// One that can't be read and is one of those, or may be, is queued as it is: that holds up no delete,
/// and no copy of it goes before the row can be read ([`Store::retire_queued`]).
pub(super) fn retire_in(
    txn: &redb::WriteTransaction,
    project_id: &str,
    which: Which<'_>,
) -> Result<usize> {
    let Items { read, unread } = catalogue_read::items_in(txn, project_id)?;
    let now = now_unix();
    let mut retired = 0;
    for (id, item) in read {
        if item.retired_unix.is_none() && which.is(&item) {
            retired += usize::from(retire_one(txn, &id, item, now)?);
        }
    }
    for u in unread.iter().filter(|u| u.may_go_with(which)) {
        tracing::error!(project = %project_id, item = %u.id,
            "a deleted thing's backup item can't be read: its copies stay until it can");
        txn.open_table(BACKUP_RETIRE_PENDING)?
            .insert(u.id.to_hex().as_str(), &[][..])?;
    }
    Ok(retired)
}

/// Retire the live item `id`, whose row is `item`, at `now`, or remove it if it is only noted.
/// Whether it is owed a note.
pub(super) fn retire_one(
    txn: &redb::WriteTransaction,
    id: &ItemId,
    mut item: BackupItem,
    now: u64,
) -> Result<bool> {
    let key = id.to_hex();
    let mut items = txn.open_table(BACKUP_ITEMS)?;
    if item.noted {
        items.remove(key.as_str())?;
        txn.open_table(BACKUP_ITEMS_BY_PROJECT)?
            .remove(by_project_key(&item.project_id, id).as_str())?;
        return Ok(false);
    }
    item.retired_unix = Some(now);
    items.insert(key.as_str(), serde_json::to_vec(&item)?.as_slice())?;
    txn.open_table(BACKUP_RETIRE_PENDING)?
        .insert(key.as_str(), &[][..])?;
    Ok(true)
}

/// The live item for `what` of `kind` in `project_id`, incarnation `generation`, made inside
/// `txn` if there is none. Refuses unless the project is registered under exactly that
/// generation (P0-CAT-1). `noted`: only to note it ([`BackupItem::noted`]); otherwise a copy is
/// about to start, and one found noted no longer is. An error if there is one that can't be read.
pub(super) fn find_or_make(
    txn: &redb::WriteTransaction,
    project_id: &str,
    generation: &str,
    kind: ItemKind,
    what: &str,
    noted: bool,
) -> Result<ItemId> {
    let project = match txn.open_table(PROJECTS)?.get(project_id)? {
        Some(v) => serde_json::from_slice::<Project>(v.value())?,
        None => anyhow::bail!("no project {project_id}: not making a backup item"),
    };
    if project.generation.as_deref() != Some(generation) {
        anyhow::bail!("project {project_id} was re-registered since its data was taken");
    }
    let live = catalogue_read::items_in(txn, project_id)?.live(Some(generation));
    if let Some((id, item)) = live.find(Which::Named(kind, what)).readable()? {
        if item.noted && !noted {
            let mut item = item.clone();
            item.noted = false;
            txn.open_table(BACKUP_ITEMS)?
                .insert(id.to_hex().as_str(), serde_json::to_vec(&item)?.as_slice())?;
        }
        return Ok(id);
    }
    let id = ItemId::random();
    let item = BackupItem {
        project_id: project_id.to_string(),
        project_generation: generation.to_string(),
        tenant_id: project.tenant_id,
        kind,
        what: what.to_string(),
        created_unix: now_unix(),
        retired_unix: None,
        retire_note: None,
        noted,
        out_of_time: None,
        agreed_micro_usd_per_gb_month: None,
        last_attempt: None,
    };
    txn.open_table(BACKUP_ITEMS)?
        .insert(id.to_hex().as_str(), serde_json::to_vec(&item)?.as_slice())?;
    txn.open_table(BACKUP_ITEMS_BY_PROJECT)?.insert(
        by_project_key(project_id, &id).as_str(),
        id.to_hex().as_bytes(),
    )?;
    Ok(id)
}

/// An item made for a database without its incarnation could be a dropped one's (P0-CAT-2), and a
/// disk's IS its owner's setting (`disk_backup`): made here, it would turn a paid backup on. A mail
/// disk's made here could outlive its plane (`mail_disk_copy`).
fn ensure_plain(kind: ItemKind, what: &str) -> Result<()> {
    anyhow::ensure!(
        !what.starts_with(mail_disk_copy::MAIL_DISK),
        "a mail disk's item is made by mail_disk_item"
    );
    anyhow::ensure!(
        !matches!(kind, ItemKind::Database | ItemKind::Disk),
        "a database's item is made by db_backup_item, a disk's by set_disk_backup"
    );
    Ok(())
}

impl Store {
    /// The live item for `what` of `kind` in project `project_id`, incarnation `generation`,
    /// made if there is none. Refuses unless the project is registered under exactly that
    /// generation (P0-CAT-1): pass the generation read before the data was taken. Not for
    /// databases ([`Self::db_backup_item`]) or disks ([`Self::set_disk_backup`]). Call it before
    /// anything is sent for the item: from then on its delete queues a retire note.
    pub fn backup_item(
        &self,
        project_id: &str,
        generation: &str,
        kind: ItemKind,
        what: &str,
    ) -> Result<ItemId> {
        ensure_plain(kind, what)?;
        let txn = self.db.begin_write()?;
        let id = find_or_make(&txn, project_id, generation, kind, what, false)?;
        txn.commit()?;
        Ok(id)
    }

    /// As [`Self::backup_item`], but only to record since when a copy is due: none is starting,
    /// so an item made here goes without a trace if the project does first.
    pub fn note_backup_item(
        &self,
        project_id: &str,
        generation: &str,
        kind: ItemKind,
        what: &str,
    ) -> Result<ItemId> {
        ensure_plain(kind, what)?;
        let txn = self.db.begin_write()?;
        let id = find_or_make(&txn, project_id, generation, kind, what, true)?;
        txn.commit()?;
        Ok(id)
    }

    /// The live item of managed-DB incarnation `incarnation` in `project_id`, incarnation
    /// `generation`, made if there is none. Refuses (P0-CAT-2) unless, in the same
    /// transaction, the project is still that generation AND its database still that
    /// incarnation: pass both as read before the data was taken. A dropped database's copy is
    /// refused here, never revived under a fresh item.
    pub fn db_backup_item(
        &self,
        project_id: &str,
        generation: &str,
        incarnation: &str,
    ) -> Result<ItemId> {
        let txn = self.db.begin_write()?;
        match db_incarnation::current_in(&txn, project_id)? {
            Some(row) if row.project_generation == generation && row.incarnation == incarnation => {
            }
            _ => anyhow::bail!(
                "the database of {project_id} was dropped or replaced since its data was taken"
            ),
        }
        let id = find_or_make(
            &txn,
            project_id,
            generation,
            ItemKind::Database,
            &db_item_what(incarnation),
            false,
        )?;
        txn.commit()?;
        Ok(id)
    }

    pub fn get_backup_item(&self, id: &ItemId) -> Result<Option<BackupItem>> {
        let txn = self.db.begin_read()?;
        read_item(&txn.open_table(BACKUP_ITEMS)?, id)
    }

    /// Whose `id` is, as its copies' records tell the keeper; `None` if no tenant's.
    pub fn backup_item_owner(&self, id: &ItemId) -> Result<Option<OwnerId>> {
        let tenant = self.get_backup_item(id)?.and_then(|i| i.tenant_id);
        Ok(tenant.map(|t| OwnerId::of(&t)))
    }

    /// `project_id`'s items, every incarnation, retired ones included: all, or an error if one can't
    /// be read. For a restore, and tests; all else asks for [`Self::live_backup_items`].
    pub fn list_backup_items(&self, project_id: &str) -> Result<Vec<(ItemId, BackupItem)>> {
        let all = catalogue_read::items_in(&self.db.begin_read()?, project_id)?;
        if let Some(u) = all.unread.first() {
            anyhow::bail!("the row of backup item {} can't be read", u.id);
        }
        Ok(all.read)
    }

    /// Items retired whose note isn't off-host yet, those whose row can't be read included.
    pub fn pending_retire_notes(&self) -> Result<Vec<ItemId>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(BACKUP_RETIRE_PENDING)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (k, _) = entry?;
            match ItemId::from_hex(k.value()) {
                Ok(id) => out.push(id),
                Err(_) => tracing::error!(key = %k.value(), "no item's id in the retire queue"),
            }
        }
        Ok(out)
    }

    /// The retire note for `item` is off-host: remember where, and stop queueing it.
    pub fn record_retire_note_sent(&self, item: &ItemId, note: SentObject) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let key = item.to_hex();
            let mut items = txn.open_table(BACKUP_ITEMS)?;
            let mut row =
                read_item(&items, item)?.with_context(|| format!("no backup item {item}"))?;
            anyhow::ensure!(
                row.retired_unix.is_some(),
                "backup item {item} is not retired"
            );
            row.retire_note = Some(note);
            items.insert(key.as_str(), serde_json::to_vec(&row)?.as_slice())?;
            txn.open_table(BACKUP_RETIRE_PENDING)?
                .remove(key.as_str())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Record a copy whose record is off-host. Recording the same record twice is a no-op:
    /// the first send time stands. Not for Files, databases or disks, of which
    /// more is kept ([`Self::record_files_copy`], [`Self::record_db_copy`],
    /// [`Self::record_disk_copy`]).
    pub fn record_backup_copy(
        &self,
        item: &ItemId,
        record: SentObject,
        taken_unix: u64,
    ) -> Result<()> {
        self.record_copy(
            item,
            record,
            taken_unix,
            None,
            CopySchedule::Nightly,
            None,
            None,
        )
    }

    /// As [`Self::record_backup_copy`], for a database's copy: its backup is the file `main`.
    pub fn record_db_copy(
        &self,
        item: &ItemId,
        record: SentObject,
        taken_unix: u64,
        main: CopyFile,
    ) -> Result<()> {
        let nightly = CopySchedule::Nightly;
        self.record_copy(item, record, taken_unix, None, nightly, Some(main), None)
    }

    /// Record a Files copy holding object-index sequence `index_seq`, sent by `schedule`, its
    /// index file `main` ([`BackupCopy::main`]; `None` only in tests of older rows). The
    /// seq is kept here so a verdict confirms what WE sent, never what a report claims.
    pub fn record_files_copy(
        &self,
        item: &ItemId,
        record: SentObject,
        taken_unix: u64,
        index_seq: u64,
        schedule: CopySchedule,
        main: Option<CopyFile>,
    ) -> Result<()> {
        self.record_copy(
            item,
            record,
            taken_unix,
            Some(index_seq),
            schedule,
            main,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)] // one flat row; its three callers each name their kind's
    pub(super) fn record_copy(
        &self,
        item: &ItemId,
        record: SentObject,
        taken_unix: u64,
        index_seq: Option<u64>,
        schedule: CopySchedule,
        main: Option<CopyFile>,
        billed_bytes: Option<u64>,
    ) -> Result<()> {
        let sent_unix = now_unix();
        let txn = self.db.begin_write()?;
        {
            let mut items = txn.open_table(BACKUP_ITEMS)?;
            let mut row =
                read_item(&items, item)?.with_context(|| format!("no backup item {item}"))?;
            anyhow::ensure!(
                !row.noted,
                "backup item {item} was only noted: its delete would send no retire note"
            );
            let kind = row.kind;
            anyhow::ensure!(
                (kind == ItemKind::Files) == index_seq.is_some(),
                "a Files copy carries its index seq, and only a Files copy does"
            );
            anyhow::ensure!(
                kind == ItemKind::Files || schedule == CopySchedule::Nightly,
                "only Files copies are sent hourly"
            );
            anyhow::ensure!(
                (kind == ItemKind::Disk) == billed_bytes.is_some(),
                "a Disk copy carries what it is billed on, and only a Disk copy does"
            );
            let key = copy_key(item, taken_unix, &record.name);
            let mut copies = txn.open_table(BACKUP_COPIES)?;
            if copies.get(key.as_str())?.is_some() {
                return Ok(());
            }
            let mut by_record = txn.open_table(BACKUP_COPIES_BY_RECORD)?;
            anyhow::ensure!(
                by_record.get(record.name.as_str())?.is_none(),
                "record {} is already another copy's",
                record.name
            );
            let sent_key = format!("{item}:{sent_unix:020}:{}", record.name);
            if let Some(main) = &main {
                copy_limit::upload_recorded(&txn, item, &main.file_id, sent_unix)?;
            }
            by_record.insert(record.name.as_str(), key.as_bytes())?;
            let copy = BackupCopy {
                item: *item,
                record,
                taken_unix,
                sent_unix,
                index_seq,
                schedule,
                main,
                verdict: None,
                doubt_unix: None,
                absent: None,
                billed_bytes,
            };
            copies.insert(key.as_str(), serde_json::to_vec(&copy)?.as_slice())?;
            txn.open_table(BACKUP_COPIES_SENT)?
                .insert(sent_key.as_str(), &[][..])?;
            if schedule == CopySchedule::Nightly && row.out_of_time.take().is_some() {
                items.insert(item.to_hex().as_str(), serde_json::to_vec(&row)?.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// `item`'s copies, oldest taken first.
    pub fn list_backup_copies(&self, item: &ItemId) -> Result<Vec<BackupCopy>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(BACKUP_COPIES)?;
        let (lo, hi) = (format!("{item}:"), format!("{item};"));
        let mut out = Vec::new();
        for entry in table.range(lo.as_str()..hi.as_str())? {
            let (_, v) = entry?;
            out.push(serde_json::from_slice(v.value())?);
        }
        Ok(out)
    }

    /// `item`'s copy taken last, of `schedule` if given, passing over any whose time
    /// [`is_to_come`] at `now`. Reads back from the newest only as far as the first match.
    pub fn latest_backup_copy(
        &self,
        item: &ItemId,
        schedule: Option<CopySchedule>,
        now: u64,
    ) -> Result<Option<BackupCopy>> {
        self.newest_copy(item, now, |c| schedule.is_none_or(|s| s == c.schedule))
    }

    /// [`Self::latest_backup_copy`] of `schedule`, passing over those checked and found bad, or
    /// no longer kept.
    pub fn good_backup_copy(
        &self,
        item: &ItemId,
        schedule: CopySchedule,
        now: u64,
    ) -> Result<Option<BackupCopy>> {
        self.newest_copy(item, now, |c| {
            c.schedule == schedule && c.verdict.as_ref().is_none_or(|v| v.good) && c.is_kept(now)
        })
    }

    /// How long `item`, whose row is `row`, has gone without a finished nightly copy at `now`;
    /// one that isn't there whole counts for nothing, one that only may be gone still does.
    /// A time still to come hides nothing: that copy is passed over for the last that isn't, or
    /// for the item's start, and if that is to come too it is late, as nothing says since when.
    pub fn nightly_age(&self, item: &ItemId, row: &BackupItem, now: u64) -> Result<NightlyAge> {
        let nightly = |c: &BackupCopy| c.schedule == CopySchedule::Nightly;
        let there = |c: &BackupCopy| c.absent.is_none_or(|a| a.why == Absence::MayBeGone);
        let last = self.newest_copy(item, now, |c| nightly(c) && there(c))?;
        let ever = last.is_some() || self.newest_copy(item, now, nightly)?.is_some();
        // Its data's time is no later than its end: the safe side if only the end is to come.
        let last_unix = last.map(|c| match is_to_come(c.sent_unix, now) {
            true => c.taken_unix,
            false => c.sent_unix,
        });
        let last_unix = last_unix.or(ever.then_some(row.created_unix));
        let since_unix = last_unix.unwrap_or(row.created_unix);
        let late = is_to_come(since_unix, now) || now.saturating_sub(since_unix) >= LATE_AFTER_SECS;
        Ok(NightlyAge {
            last_unix,
            since_unix,
            late,
        })
    }

    pub(super) fn newest_copy(
        &self,
        item: &ItemId,
        now: u64,
        wanted: impl Fn(&BackupCopy) -> bool,
    ) -> Result<Option<BackupCopy>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(BACKUP_COPIES)?;
        let (lo, hi) = (format!("{item}:"), format!("{item};"));
        for entry in table.range(lo.as_str()..hi.as_str())?.rev() {
            let (_, v) = entry?;
            let copy: BackupCopy = serde_json::from_slice(v.value())?;
            if wanted(&copy) && !is_to_come(copy.taken_unix, now) {
                return Ok(Some(copy));
            }
        }
        Ok(None)
    }
}
