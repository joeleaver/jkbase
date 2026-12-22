//! The outbox of files-limit transitions (`backup_ledger`): each is told the operator once and
//! then waits for whatever mails the owner. Nothing does yet, and with managed mail switched
//! off nothing can, so what waits must stay small and true for as long as that takes:
//!
//! - **Queued with the level**, in one transaction: a crash loses no transition, nor makes one.
//! - **The operator first.** [`Store::backup_alerts`] hands out what isn't logged yet;
//!   [`Store::backup_alerted`] marks it. A crash in between logs one twice, never none.
//! - **Then one notice an owner.** An alerted transition joins the one already waiting: from
//!   where that began to where the owner is now. One that led back is dropped: there is
//!   nothing left to tell. So the outbox is as long as the owners who crossed a level and
//!   were not told, however often they do.
//! - A notice holds ids the server minted and numbers, no name a tenant chose.

use super::backup_ledger::{BackupOwner, LimitLevel, Usage, decode};
use super::*;
use std::collections::HashMap;

/// The sequence number of the last notice, in [`BACKUP_STATE`].
const NOTICE_SEQ: &str = "limit_notice_seq";

/// One level transition, for the operator alert and the owner's notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitNotice {
    pub owner: BackupOwner,
    pub from: LimitLevel,
    pub to: LimitLevel,
    pub at: u64,
    pub used: Usage,
    pub limit: Usage,
    /// The operator was told: it waits for its owner alone.
    #[serde(default)]
    pub alerted: bool,
}

/// Queue `notice` in `txn`, the transaction that moved the level.
pub(super) fn queue_in(txn: &redb::WriteTransaction, notice: &LimitNotice) -> Result<()> {
    let mut clocks = txn.open_table(BACKUP_STATE)?;
    let seq = clocks.get(NOTICE_SEQ)?.map_or(0, |v| v.value()) + 1;
    clocks.insert(NOTICE_SEQ, seq)?;
    txn.open_table(BACKUP_LIMIT_NOTICES)?.insert(
        format!("{seq:020}").as_str(),
        serde_json::to_vec(notice)?.as_slice(),
    )?;
    Ok(())
}

/// Every queued notice, oldest first.
fn queued(
    table: &impl redb::ReadableTable<&'static str, &'static [u8]>,
) -> Result<Vec<(String, LimitNotice)>> {
    let mut out = Vec::new();
    for e in table.iter()? {
        let (k, v) = e?;
        out.push((k.value().to_string(), serde_json::from_slice(v.value())?));
    }
    Ok(out)
}

impl Store {
    /// The transitions the operator wasn't told of, oldest first, each with the key
    /// [`Self::backup_alerted`] takes once it is logged.
    pub fn backup_alerts(&self) -> Result<Vec<(String, LimitNotice)>> {
        let mut all = queued(&self.db.begin_read()?.open_table(BACKUP_LIMIT_NOTICES)?)?;
        all.retain(|(_, n)| !n.alerted);
        Ok(all)
    }

    /// The operator was told of `keys`: each now waits for its owner, joined to what already did
    /// (module docs). A key told before, or gone, changes nothing.
    pub fn backup_alerted(&self, keys: &[String]) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(BACKUP_LIMIT_NOTICES)?;
            let mut waiting: HashMap<String, (String, LimitNotice)> = HashMap::new();
            for (key, n) in queued(&table)? {
                if n.alerted {
                    waiting.insert(n.owner.as_ledger().key()?, (key, n));
                }
            }
            for key in keys {
                let row: Option<LimitNotice> = decode(table.get(key.as_str())?)?;
                let Some(mut n) = row.filter(|n| !n.alerted) else {
                    continue;
                };
                n.alerted = true;
                let owner = n.owner.as_ledger().key()?;
                if let Some((before, was)) = waiting.remove(&owner) {
                    table.remove(before.as_str())?;
                    n.from = was.from;
                }
                if n.from == n.to {
                    table.remove(key.as_str())?;
                    continue;
                }
                table.insert(key.as_str(), serde_json::to_vec(&n)?.as_slice())?;
                waiting.insert(owner, (key.clone(), n));
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Take up to `max` notices for their owners, oldest first, removing them in the same
    /// transaction. Never one the operator wasn't told of.
    pub fn drain_backup_notices(&self, max: usize) -> Result<Vec<LimitNotice>> {
        let txn = self.db.begin_write()?;
        let out = {
            let mut table = txn.open_table(BACKUP_LIMIT_NOTICES)?;
            let mut out = Vec::new();
            for (key, n) in queued(&table)? {
                if out.len() == max {
                    break;
                }
                if n.alerted {
                    table.remove(key.as_str())?;
                    out.push(n);
                }
            }
            out
        };
        txn.commit()?;
        Ok(out)
    }
}
