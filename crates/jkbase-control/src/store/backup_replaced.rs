//! The files limit across a hand restore (`jkbase-server restore-files`). The replaced store's
//! index says which off-host files only it named, and each goes to the tail by file id. An index
//! that can't be read (often why there is a restore) says nothing, yet those files stay locked;
//! what is counted for it then is a bound, never less than the provider holds (P0-LED).

use super::backup_ledger::{add_tail_in, decode, expiry_day, tail_expiry};
use super::slow_ledger::{MAX_ID, ensure_plain};
use super::*;

impl Store {
    /// What the ledger holds for `project_id` besides the tail: its named total, which only drops
    /// once what left it is in the tail, and everything its owner has booked. Another project's
    /// booking may be in it: a send cut off by a crash doesn't say whose it was.
    pub fn backup_held(&self, owner: LedgerOwner<'_>, project_id: &str) -> Result<Usage> {
        let key = owner.key()?;
        let txn = self.db.begin_read()?;
        let named: Option<NamedRow> = decode(
            txn.open_table(BACKUP_NAMED)?
                .get(format!("{key}\0{project_id}").as_str())?,
        )?;
        let booked: Usage =
            decode(txn.open_table(BACKUP_RESERVED)?.get(key.as_str())?)?.unwrap_or_default();
        Ok(named.map_or(booked, |n| {
            booked.plus(Usage {
                bytes: n.bytes,
                files: n.files,
            })
        }))
    }

    /// Settle restore `restore` of `project_id` (as `generation`): count `unread` in `owner`'s
    /// tail from `now`, once however often it is called. Zero settles one whose files were
    /// counted by id. The project needn't exist any more: its files are locked all the same.
    /// `true` if this call settled it.
    pub fn settle_replaced(
        &self,
        owner: LedgerOwner<'_>,
        project_id: &str,
        generation: &str,
        restore: &str,
        unread: Usage,
        now: u64,
    ) -> Result<bool> {
        for (what, id) in [
            ("project id", project_id),
            ("generation", generation),
            ("restore id", restore),
        ] {
            ensure_plain(what, id, MAX_ID)?;
        }
        let key = owner.key()?;
        // Beside the tail's file ids, which are bare hex.
        let seen_key = format!("{project_id}\0{generation}\0replaced-{restore}");
        let day = expiry_day(now);
        let txn = self.db.begin_write()?;
        {
            let mut seen = txn.open_table(BACKUP_TAIL_SEEN)?;
            if seen.get(seen_key.as_str())?.is_some() {
                return Ok(false);
            }
            seen.insert(seen_key.as_str(), tail_expiry(day))?;
        }
        if !unread.is_zero() {
            add_tail_in(&txn, &key, day, unread)?;
        }
        txn.commit()?;
        Ok(true)
    }
}
