//! How many copies may be sent: the bound per item and tenant that keeps an on-demand loop from
//! being cost nobody can undo (module docs of `backup_catalogue`).

use super::*;
use jkbase_backup::ItemId;

/// The keys in `BACKUP_COPIES_SENT` of `item`'s day before `now`, none that [`is_to_come`].
fn today(item: &ItemId, now: u64) -> (String, String) {
    let (since, until) = (
        now.saturating_sub(DAY_SECS),
        now.saturating_add(CLOCK_SLACK_SECS),
    );
    (
        format!("{item}:{since:020}"),
        format!("{item}:{until:020};"),
    )
}

/// Copies of `item` sent in the day before `now`.
fn copies_today(txn: &impl ReadTxn, item: &ItemId, now: u64) -> Result<usize> {
    let table = txn.read_table(BACKUP_COPIES_SENT)?;
    let (lo, hi) = today(item, now);
    Ok(table.range(lo.as_str()..hi.as_str())?.count())
}

/// The upload of `file_id` for `item`, begun at `unix`, in `BACKUP_COPIES_SENT`. No record's name is
/// like it.
fn upload_key(item: &ItemId, unix: u64, file_id: &str) -> String {
    format!("{item}:{unix:020}:o/{file_id}")
}

/// `file_id`'s copy is recorded, and that row counts for it from now on. An upload longer than a day
/// counts no more by itself.
pub(super) fn upload_recorded(
    txn: &redb::WriteTransaction,
    item: &ItemId,
    file_id: &str,
    now: u64,
) -> Result<()> {
    let mut table = txn.open_table(BACKUP_COPIES_SENT)?;
    let (lo, hi) = (
        upload_key(item, now.saturating_sub(DAY_SECS), ""),
        format!("{item};"),
    );
    let ours = format!(":o/{file_id}");
    table.retain_in(lo.as_str()..hi.as_str(), |k, _| !k.ends_with(&ours))?;
    Ok(())
}

/// When the upload was begun whose [`upload_key`] this is; `None` for a copy's row. An error if it can't
/// be told: an upload there was isn't none.
fn begun_unix(key: &str) -> Result<Option<u64>> {
    let mut parts = key.splitn(3, ':').skip(1);
    let (Some(unix), Some(name)) = (parts.next(), parts.next()) else {
        anyhow::bail!("the row of an upload can't be read: {key}");
    };
    if !name.starts_with("o/") {
        return Ok(None);
    }
    let unix = unix.parse();
    Ok(Some(unix.with_context(|| {
        format!("the row of an upload can't be read: {key}")
    })?))
}

fn may_send(txn: &impl ReadTxn, item: &ItemId, per_item_per_day: usize, now: u64) -> Result<bool> {
    let items = txn.read_table(BACKUP_ITEMS)?;
    let Some(this) = read_item(&items, item)? else {
        return Ok(false);
    };
    if this.retired_unix.is_some() || copies_today(txn, item, now)? >= per_item_per_day {
        return Ok(false);
    }
    let (mut live, mut sent) = (0usize, 0usize);
    for entry in items.iter()? {
        let (k, v) = entry?;
        // One that can't be read gives its tenant no copy, and takes none from it: nothing is sent for
        // it either, and it must stop nobody else's.
        let (Ok(id), Ok(other)) = (
            ItemId::from_hex(k.value()),
            serde_json::from_slice::<BackupItem>(v.value()),
        ) else {
            continue;
        };
        if other.tenant_id != this.tenant_id || other.kind != this.kind {
            continue;
        }
        if other.retired_unix.is_none() {
            live += 1;
        }
        sent += copies_today(txn, &id, now)?;
    }
    Ok(sent < live.saturating_mul(per_item_per_day))
}

impl Store {
    /// Whether another copy of `item` may be sent now: at most `per_item_per_day` copies of it
    /// sent in the last 24 h (whenever their data was taken), and its tenant at most that many per live item of the same kind across
    /// all its projects — retired items' copies still count, so deleting and recreating a
    /// project (or database) buys no extra copies. A retired item gets none.
    pub fn may_send_backup_copy(&self, item: &ItemId, per_item_per_day: usize) -> Result<bool> {
        may_send(&self.db.begin_read()?, item, per_item_per_day, now_unix())
    }

    /// Count the upload of `file_id` for `item` against that same allowance before its first byte goes;
    /// `false`, and nothing counted, if none is left. One that comes to nothing stays counted: it may
    /// have left a locked file, or parts, at the provider. Recorded, it is one copy like any other.
    pub fn begin_backup_upload(
        &self,
        item: &ItemId,
        file_id: &str,
        per_item_per_day: usize,
    ) -> Result<bool> {
        let now = now_unix();
        let txn = self.db.begin_write()?;
        if !may_send(&txn, item, per_item_per_day, now)? {
            return Ok(false);
        }
        txn.open_table(BACKUP_COPIES_SENT)?
            .insert(upload_key(item, now, file_id).as_str(), &[][..])?;
        txn.commit()?;
        Ok(true)
    }

    /// When the last upload for `item` was begun that no copy was recorded of, in the day before `now`:
    /// it failed, was cut off, or is still under way.
    pub fn unrecorded_upload(&self, item: &ItemId, now: u64) -> Result<Option<u64>> {
        let table = self.db.begin_read()?.open_table(BACKUP_COPIES_SENT)?;
        let (lo, hi) = today(item, now);
        for row in table.range(lo.as_str()..hi.as_str())?.rev() {
            if let Some(unix) = begun_unix(row?.0.value())? {
                return Ok(Some(unix));
            }
        }
        Ok(None)
    }
}
