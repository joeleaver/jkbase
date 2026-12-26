//! How many copies may be sent: the bound per item and tenant that keeps an on-demand loop from
//! being cost nobody can undo (module docs of `backup_catalogue`).

use super::*;
use jkbase_backup::ItemId;

/// Copies of `item` sent in the day before `now`, none that [`is_to_come`].
fn copies_today(txn: &impl ReadTxn, item: &ItemId, now: u64) -> Result<usize> {
    let table = txn.read_table(BACKUP_COPIES_SENT)?;
    let (since, until) = (
        now.saturating_sub(DAY_SECS),
        now.saturating_add(CLOCK_SLACK_SECS),
    );
    let (lo, hi) = (
        format!("{item}:{since:020}"),
        format!("{item}:{until:020};"),
    );
    Ok(table.range(lo.as_str()..hi.as_str())?.count())
}

impl Store {
    /// Whether another copy of `item` may be sent now: at most `per_item_per_day` copies of it
    /// sent in the last 24 h (whenever their data was taken), and its tenant at most that many per live item of the same kind across
    /// all its projects — retired items' copies still count, so deleting and recreating a
    /// project (or database) buys no extra copies. A retired item gets none.
    pub fn may_send_backup_copy(&self, item: &ItemId, per_item_per_day: usize) -> Result<bool> {
        let now = now_unix();
        let txn = self.db.begin_read()?;
        let items = txn.open_table(BACKUP_ITEMS)?;
        let Some(this) = read_item(&items, item)? else {
            return Ok(false);
        };
        if this.retired_unix.is_some() || copies_today(&txn, item, now)? >= per_item_per_day {
            return Ok(false);
        }
        let (mut live, mut sent) = (0usize, 0usize);
        for entry in items.iter()? {
            let (k, v) = entry?;
            let other: BackupItem = serde_json::from_slice(v.value())?;
            if other.tenant_id != this.tenant_id || other.kind != this.kind {
                continue;
            }
            if other.retired_unix.is_none() {
                live += 1;
            }
            sent += copies_today(&txn, &ItemId::from_hex(k.value())?, now)?;
        }
        Ok(sent < live.saturating_mul(per_item_per_day))
    }
}
