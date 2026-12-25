//! The ledger's bookings ([`super::backup_ledger`]): what sends hold while their bytes are in
//! flight, checked against the owner's limit as they are taken, and given back with the named
//! total that then counts what landed.

use super::backup_ledger::{
    decode, limit_in, named_in, over, set_named_in, update_level_in, used_parts,
};
use super::*;
use redb::ReadableTableMetadata;

/// [`Store::release_backup`], in the caller's transaction, whose own writes the level counts.
fn release_in(
    txn: &redb::WriteTransaction,
    owner: LedgerOwner<'_>,
    booked: Usage,
    now: u64,
) -> Result<()> {
    let key = owner.key()?;
    {
        let mut table = txn.open_table(BACKUP_RESERVED)?;
        let held: Usage = decode(table.get(key.as_str())?)?.unwrap_or_default();
        let left = held.minus(booked);
        if left.is_zero() {
            table.remove(key.as_str())?;
        } else {
            table.insert(key.as_str(), serde_json::to_vec(&left)?.as_slice())?;
        }
    }
    level_in(txn, owner, now)
}

/// `owner`'s level by what `txn` leaves it using.
pub(super) fn level_in(
    txn: &redb::WriteTransaction,
    owner: LedgerOwner<'_>,
    now: u64,
) -> Result<()> {
    let key = owner.key()?;
    let (named, tail, reserved) = used_parts(txn, &key, now)?;
    let used = named.plus(tail).plus(reserved);
    update_level_in(txn, owner, used, limit_in(txn, &key)?, false, now)
}

impl Store {
    /// Book `bytes` and `files` for a send by `owner`, if used + this fits its limit; else
    /// [`Reserve::Refused`] and nothing booked, so the caller waits. Either way the owner's
    /// level follows its usage before this in the same transaction (module docs), queueing a
    /// notice on a transition; a refusal also stamps [`LimitState::last_refused`].
    pub fn reserve_backup(
        &self,
        owner: LedgerOwner<'_>,
        bytes: u64,
        files: u64,
        now: u64,
    ) -> Result<Reserve> {
        self.reserve(owner, Usage { bytes, files }, true, now)
    }

    /// [`Self::reserve_backup`] for several files together. That they don't fit says nothing of the
    /// first alone, so a refusal here is no refused send: nothing is written.
    pub fn reserve_backup_together(
        &self,
        owner: LedgerOwner<'_>,
        ask: Usage,
        now: u64,
    ) -> Result<Reserve> {
        self.reserve(owner, ask, false, now)
    }

    fn reserve(
        &self,
        owner: LedgerOwner<'_>,
        ask: Usage,
        alone: bool,
        now: u64,
    ) -> Result<Reserve> {
        let key = owner.key()?;
        let txn = self.db.begin_write()?;
        let outcome = {
            let (named, tail, reserved) = used_parts(&txn, &key, now)?;
            let limit = limit_in(&txn, &key)?;
            let used = named.plus(tail).plus(reserved);
            let refused = over(used.plus(ask), limit);
            if refused && !alone {
                return Ok(Reserve::Refused);
            }
            update_level_in(&txn, owner, used, limit, refused, now)?;
            if refused {
                Reserve::Refused
            } else {
                txn.open_table(BACKUP_RESERVED)?.insert(
                    key.as_str(),
                    serde_json::to_vec(&reserved.plus(ask))?.as_slice(),
                )?;
                Reserve::Granted
            }
        };
        self.commit(txn)?;
        Ok(outcome)
    }

    /// Give back a reservation once its send is done (or abandoned). Set the named totals
    /// first, so used never dips below what is off-host. What the send landed counts by itself
    /// now, so the owner's level follows (module docs).
    pub fn release_backup(
        &self,
        owner: LedgerOwner<'_>,
        bytes: u64,
        files: u64,
        now: u64,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        release_in(&txn, owner, Usage { bytes, files }, now)?;
        self.commit(txn)?;
        Ok(())
    }

    /// [`Self::set_backup_named`] to `named`, then [`Self::release_backup`] of `booked`, in one
    /// transaction: at no instant is a send that landed counted by neither (P0-LED-1), and none is
    /// left counted by both. Without `named` (the index's total may not be taken over yet) the old
    /// one grows by `booked`, so what is counted stays the same until a later one is set. `None`,
    /// and the booking stays, where the total can't be set.
    pub fn settle_backup_send(
        &self,
        (project_id, generation): (&str, &str),
        named: Option<Usage>,
        owner: LedgerOwner<'_>,
        booked: Usage,
        now: u64,
    ) -> Result<Option<bool>> {
        let txn = self.db.begin_write()?;
        let named = match named {
            Some(named) => named,
            None => match named_in(&txn, project_id, generation)? {
                Some(old) => old.plus(booked),
                None => return Ok(None),
            },
        };
        let changed = set_named_in(&txn, project_id, generation, named)?;
        if changed.is_none() {
            return Ok(None);
        }
        release_in(&txn, owner, booked, now)?;
        self.commit(txn)?;
        Ok(changed)
    }

    /// Drop every reservation: at start-up, before the (single) sender runs, nothing is in
    /// flight. Returns how many owners held one.
    pub fn reset_backup_reservations(&self) -> Result<usize> {
        let txn = self.db.begin_write()?;
        let n = {
            let mut table = txn.open_table(BACKUP_RESERVED)?;
            let n = table.len()? as usize;
            table.retain(|_, _| false)?;
            n
        };
        self.commit(txn)?;
        Ok(n)
    }
}
