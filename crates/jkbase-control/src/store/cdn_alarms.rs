//! The CDN's alarms, kept until somebody has been told ([`crate::cdn::alarms_told`]). Raising one
//! only notes it in memory, as that may happen anywhere, also within a transaction;
//! [`Store::cdn_keep_alarms`] puts them on record, so that a restart loses a minute's at most.

use super::cdn_mark::lock;
use super::*;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// The outside check asks once a day, and may miss one.
pub(crate) const TOLD_SECS: u64 = 3 * 24 * 60 * 60;
/// One that goes on is written down this often.
const WRITTEN_EVERY_SECS: u64 = 3600;

/// What was seen to be wrong. What can be read off the records at any time isn't here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CdnAlarm {
    StillServes,
    UsageUnread,
    StoppedByProvider,
    NotSurelyOurs,
    CapAboveBudget,
    PurgesUnread,
    NameFreed,
}

impl CdnAlarm {
    const ALL: [Self; 7] = [
        Self::StillServes,
        Self::UsageUnread,
        Self::StoppedByProvider,
        Self::NotSurelyOurs,
        Self::CapAboveBudget,
        Self::PurgesUnread,
        Self::NameFreed,
    ];

    /// In [`BACKUP_STATE`].
    fn key(self) -> &'static str {
        match self {
            Self::StillServes => "cdn_alarm_still_serves",
            Self::UsageUnread => "cdn_alarm_usage_unread",
            Self::StoppedByProvider => "cdn_alarm_stopped_by_provider",
            Self::NotSurelyOurs => "cdn_alarm_not_surely_ours",
            Self::CapAboveBudget => "cdn_alarm_cap_above_budget",
            Self::PurgesUnread => "cdn_alarm_purges_unread",
            Self::NameFreed => "cdn_alarm_name_freed",
        }
    }
}

pub(super) type Raised = Mutex<BTreeMap<CdnAlarm, u64>>;

impl Store {
    pub fn cdn_alarm(&self, what: CdnAlarm) {
        lock(&self.cdn_alarms).insert(what, crate::auth::timestamp());
    }

    /// Put on record what was raised. Not within a transaction.
    pub fn cdn_keep_alarms(&self) -> Result<()> {
        let raised = lock(&self.cdn_alarms).clone();
        let mut new = Vec::new();
        {
            let txn = self.db.begin_read()?;
            let t = txn.open_table(BACKUP_STATE)?;
            for (what, at) in raised {
                let kept = t.get(what.key())?.map(|v| v.value());
                if kept.is_none_or(|k| at.abs_diff(k) >= WRITTEN_EVERY_SECS) {
                    new.push((what, at));
                }
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        for (what, at) in new {
            txn.open_table(BACKUP_STATE)?.insert(what.key(), at)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// The alarms a person must still hear of, and when each was raised last.
    pub fn cdn_alarms(&self, now: u64) -> Result<Vec<(CdnAlarm, u64)>> {
        let raised = lock(&self.cdn_alarms).clone();
        let txn = self.db.begin_read()?;
        let t = txn.open_table(BACKUP_STATE)?;
        let mut out = Vec::new();
        for what in CdnAlarm::ALL {
            let kept = t.get(what.key())?.map(|v| v.value());
            let last = kept.max(raised.get(&what).copied());
            out.extend(
                last.filter(|at| now.abs_diff(*at) < TOLD_SECS)
                    .map(|at| (what, at)),
            );
        }
        Ok(out)
    }
}
