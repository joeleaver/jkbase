//! Copies dropped for not finishing in the time one has: the project may be too large to be
//! copied in time, or the provider or the server was too slow. Kept on the item until a nightly
//! copy is finished (`Store::record_copy`), so a restart forgets none counted; the copy under way
//! that it ends is not.

use super::backup_catalogue::read_item;
use super::*;
use jkbase_backup::ItemId;
use jkbase_common::backup::OutOfTime;

impl Store {
    /// A nightly copy of `item`, begun with `files` files in the project, was dropped: it hadn't
    /// finished in time. Nothing to note if the item is gone or retired.
    pub fn note_copy_out_of_time(&self, item: &ItemId, files: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut items = txn.open_table(BACKUP_ITEMS)?;
            let Some(mut row) = read_item(&items, item)?.filter(|i| i.retired_unix.is_none())
            else {
                return Ok(());
            };
            let copies = row.out_of_time.map_or(0, |o| o.copies).saturating_add(1);
            row.out_of_time = Some(OutOfTime { copies, files });
            items.insert(item.to_hex().as_str(), serde_json::to_vec(&row)?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }
}
