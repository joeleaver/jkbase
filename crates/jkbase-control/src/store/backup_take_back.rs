//! An upload the provider turned out never to have got, taken back out of the tail
//! ([`super::backup_ledger`]). It is the one way out of the tail before a lock would end, so it is
//! the caller's to be sure that nothing is locked under that file id, nor will be (P0-LED-1).

use super::backup_booking::level_in;
use super::backup_ledger::{DAY, Incarnation, decode, tail_key};
use super::slow_ledger::{MAX_ID, ensure_plain};
use super::*;

impl Store {
    /// Stop counting `files` (file id, and the bytes each was counted at) of `project_id`'s
    /// incarnation `generation`: each leaves the tail row it went into, and is no longer remembered
    /// as counted, so one counted again after all counts. Their owner's level follows, with its
    /// notice, in the same transaction.
    ///
    /// Only what is certainly in the tail leaves it: a file never counted, or whose row ran out or
    /// holds less than it, is passed over. Returns how many were taken back (with none, nothing is
    /// written), or `None` if the project is neither registered under `generation` nor deleted from
    /// it with cleanup pending: whose tail they are in isn't known then, and they stay in it.
    pub fn take_back_tail(
        &self,
        project_id: &str,
        generation: &str,
        files: &[(&str, u64)],
        now: u64,
    ) -> Result<Option<usize>> {
        ensure_plain("project id", project_id, MAX_ID)?;
        ensure_plain("generation", generation, MAX_ID)?;
        for (id, _) in files {
            ensure_plain("file id", id, MAX_ID)?;
        }
        let txn = self.db.begin_write()?;
        let Some(inc) = Incarnation::find(&txn, project_id, generation)? else {
            return Ok(None);
        };
        let owner = inc.owner();
        let mut taken = 0;
        {
            let mut seen = txn.open_table(BACKUP_TAIL_SEEN)?;
            let mut tail = txn.open_table(BACKUP_TAIL)?;
            for (id, bytes) in files {
                let seen_key = format!("{project_id}\0{generation}\0{id}");
                let Some(expires) = seen.get(seen_key.as_str())?.map(|v| v.value()) else {
                    continue;
                };
                let key = tail_key(&owner.key()?, expires / DAY);
                let row: Usage = decode(tail.get(key.as_str())?)?.unwrap_or_default();
                if expires <= now || row.files == 0 || row.bytes < *bytes {
                    continue;
                }
                let left = row.minus(Usage {
                    bytes: *bytes,
                    files: 1,
                });
                if left.is_zero() {
                    tail.remove(key.as_str())?;
                } else {
                    tail.insert(key.as_str(), serde_json::to_vec(&left)?.as_slice())?;
                }
                seen.remove(seen_key.as_str())?;
                taken += 1;
            }
        }
        if taken > 0 {
            level_in(&txn, owner, now)?;
            self.commit(txn)?;
        }
        Ok(Some(taken))
    }
}
