//! What a project may spend on the CDN in a month, what it has, and what its owner was told
//! (docs/static-edge-cdn-design.md, "Paying for CDN traffic").
//!
//! - **Nothing until the platform admin says how much**: no row is a budget of 0.
//! - **A budget is one incarnation's.** It goes with the project's row, and one that outlived a
//!   delete counts for nobody.
//! - **Usage never goes back within a month.** The provider's figures lag and may be corrected;
//!   a lower one would hand out the same bytes twice.
//! - **One warning per threshold and month.** After a raise, the thresholds the use is now below
//!   warn again: 80% of the new budget is news. The same goes for the hours it lasts at the
//!   present speed.

use super::cdn_zones::generation_in;
use super::*;
use jkbase_cdn::ZoneUsage;
use jkbase_common::cdn::{
    ByRegion, CdnMonth, CdnNotice, HOURS_LEFT, THRESHOLDS, cost_micro_usd, reached,
};
use std::collections::BTreeMap;

/// Notices kept: some years of them, unless the budget is changed all the time.
const NOTICES_KEPT: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnBudgetRow {
    pub generation: String,
    pub bytes: u64,
    pub set_unix: u64,
    /// It is a restored copy's, and hasn't been set since: it may have been changed, to 0 too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outdated: bool,
    /// The month `warned` is about, `YYYY-MM`.
    #[serde(default)]
    pub month: String,
    /// The highest of [`THRESHOLDS`] the owner was told of this month; 0 for none.
    #[serde(default)]
    pub warned: u8,
    /// The lowest of [`HOURS_LEFT`] told this month; `None` for none.
    #[serde(default)]
    pub warned_hours: Option<u64>,
    /// Oldest first.
    #[serde(default)]
    pub notices: Vec<CdnNotice>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnUsageRow {
    pub delivered: u64,
    pub by_region: ByRegion,
    /// Fetched from us by the zone, counted by us.
    #[serde(default)]
    pub origin: u64,
}

/// `YYYY-MM` of the UTC month `now` is in.
pub fn cdn_month(now: u64) -> jkbase_cdn::Month {
    use chrono::{TimeZone, Utc};
    let (start_unix, end_unix) = month_bounds(now);
    let day = Utc.timestamp_opt(start_unix as i64, 0).single();
    jkbase_cdn::Month {
        name: day
            .map(|d| d.format("%Y-%m").to_string())
            .unwrap_or_default(),
        start_unix,
        end_unix,
    }
}

/// The highest threshold `spend` has reached; 0 for none.
fn level(spend: u64, budget: u64) -> u8 {
    let hit = |p: &&u8| reached(spend, budget, **p);
    THRESHOLDS.iter().rev().find(hit).copied().unwrap_or(0)
}

fn row_in(
    t: &impl ReadableTable<&'static str, &'static [u8]>,
    owner: &CdnOwner,
) -> Result<Option<CdnBudgetRow>> {
    let Some(v) = t.get(owner.project_id.as_str())? else {
        return Ok(None);
    };
    let row: CdnBudgetRow =
        serde_json::from_slice(v.value()).context("a CDN budget can't be read")?;
    Ok((row.generation == owner.generation).then_some(row))
}

pub(super) fn budget_in(
    txn: &redb::WriteTransaction,
    owner: &CdnOwner,
) -> Result<Option<CdnBudgetRow>> {
    row_in(&txn.open_table(CDN_BUDGETS)?, owner)
}

/// Mark every budget [`CdnBudgetRow::outdated`]. One that can't be read has to be set again anyway.
pub(super) fn outdate_in(txn: &redb::WriteTransaction) -> Result<()> {
    let mut t = txn.open_table(CDN_BUDGETS)?;
    let mut rows: Vec<(String, CdnBudgetRow)> = Vec::new();
    for e in t.iter()? {
        let (k, v) = e?;
        if let Ok(row) = serde_json::from_slice(v.value()) {
            rows.push((k.value().into(), row));
        }
    }
    for (k, mut row) in rows {
        row.outdated = true;
        t.insert(k.as_str(), serde_json::to_vec(&row)?.as_slice())?;
    }
    Ok(())
}

fn usage_key(zone_id: u64, month: &str) -> String {
    format!("{zone_id:020}|{month}")
}

impl Store {
    /// `None`: never set, which is 0.
    pub fn cdn_budget(&self, owner: &CdnOwner) -> Result<Option<CdnBudgetRow>> {
        row_in(&self.db.begin_read()?.open_table(CDN_BUDGETS)?, owner)
    }

    /// Set `project_id`'s budget from now on. `None`: no such project. `spend` is this month's.
    pub fn cdn_set_budget(
        &self,
        project_id: &str,
        bytes: u64,
        spend: u64,
        now: u64,
    ) -> Result<Option<CdnOwner>> {
        let txn = self.cdn_write()?;
        let Some(generation) = generation_in(&txn, project_id)? else {
            return Ok(None);
        };
        let owner = CdnOwner {
            project_id: project_id.into(),
            generation: generation.clone(),
        };
        {
            let mut t = txn.open_table(CDN_BUDGETS)?;
            // One that can't be read is replaced: only its warnings are lost.
            let mut row = row_in(&t, &owner).ok().flatten().unwrap_or(CdnBudgetRow {
                generation,
                bytes: 0,
                set_unix: now,
                outdated: false,
                month: String::new(),
                warned: 0,
                warned_hours: None,
                notices: Vec::new(),
            });
            (row.bytes, row.set_unix, row.outdated) = (bytes, now, false);
            // Below a threshold again: it is to warn once more. Lowering warns with the next look.
            row.warned = row.warned.min(level(spend, bytes));
            row.warned_hours = None;
            t.insert(project_id, serde_json::to_vec(&row)?.as_slice())?;
        }
        txn.commit()?;
        Ok(Some(owner))
    }

    /// Note a warning if `spend` has reached a threshold the owner wasn't told of this month, or
    /// the budget ends sooner than they were told. Of several at once, the most urgent is told,
    /// a share before a speed. `bound`: what they may spend, if that isn't the budget on record.
    /// `ends_unix`: when the budget ends at the present speed.
    /// `figures_unix`: when `spend` was read. Returns the new notice.
    pub fn cdn_note_spend(
        &self,
        owner: &CdnOwner,
        spend: u64,
        bound: Option<u64>,
        ends_unix: Option<u64>,
        figures_unix: Option<u64>,
        now: u64,
    ) -> Result<Option<CdnNotice>> {
        let month = cdn_month(now).name;
        // The share and hours to have been told of after this, and whether it is for the hours.
        let due = |r: &CdnBudgetRow| {
            let (warned, hours) = match r.month == month {
                true => (r.warned, r.warned_hours),
                false => (0, None),
            };
            let bytes = bound.unwrap_or(r.bytes);
            let level = level(spend, bytes);
            let left = ends_unix.map(|e| e.saturating_sub(now));
            let within = |h: &&u64| left.is_some_and(|s| s <= **h * 3600);
            let sooner = (HOURS_LEFT.iter().rev().find(within).copied())
                .filter(|h| hours.is_none_or(|told| *h < told) && level < 100);
            if bytes == 0 {
                None
            } else if level > warned {
                Some((level, hours, None))
            } else {
                sooner.map(|h| (warned, sooner, Some(h)))
            }
        };
        // Nearly always nothing: don't queue for the writer.
        if self.cdn_budget(owner)?.as_ref().and_then(due).is_none() {
            return Ok(None);
        }
        let txn = self.cdn_write()?;
        let notice = {
            let mut t = txn.open_table(CDN_BUDGETS)?;
            let Some(mut row) = row_in(&t, owner)? else {
                return Ok(None);
            };
            let Some((warned, warned_hours, hours_left)) = due(&row) else {
                return Ok(None);
            };
            let bytes = bound.unwrap_or(row.bytes);
            let share = u128::from(spend) * 100 / u128::from(bytes.max(1));
            let notice = CdnNotice {
                at_unix: now,
                month: month.clone(),
                percent: match hours_left {
                    Some(_) => share.min(99) as u8,
                    None => warned,
                },
                used_bytes: spend,
                budget_bytes: bytes,
                hours_left,
                figures_unix,
            };
            (row.month, row.warned, row.warned_hours) = (month, warned, warned_hours);
            row.notices.push(notice.clone());
            let extra = row.notices.len().saturating_sub(NOTICES_KEPT);
            row.notices.drain(..extra);
            t.insert(
                owner.project_id.as_str(),
                serde_json::to_vec(&row)?.as_slice(),
            )?;
            notice
        };
        txn.commit()?;
        Ok(Some(notice))
    }

    fn cdn_change_usage(
        &self,
        zone_id: u64,
        month: &str,
        f: impl FnOnce(&mut CdnUsageRow),
    ) -> Result<()> {
        let key = usage_key(zone_id, month);
        let txn = self.cdn_write()?;
        {
            let mut t = txn.open_table(CDN_USAGE)?;
            let was: CdnUsageRow = match t.get(key.as_str())? {
                Some(v) => {
                    serde_json::from_slice(v.value()).context("a CDN usage row can't be read")?
                }
                None => Default::default(),
            };
            let mut row = was.clone();
            f(&mut row);
            if row == was {
                return Ok(());
            }
            t.insert(key.as_str(), serde_json::to_vec(&row)?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// The provider's figures for `zone_id` in `month`, if they are higher than those we have.
    pub fn cdn_note_usage(&self, zone_id: u64, month: &str, usage: &ZoneUsage) -> Result<()> {
        self.cdn_change_usage(zone_id, month, |row| {
            if usage.delivered > row.delivered {
                row.delivered = usage.delivered;
                row.by_region = usage.by_region.clone();
            }
        })
    }

    /// `bytes` more were sent to the zone by origin. For the files address's meter, which adds
    /// them up and calls now and then, as it does for the bandwidth quota.
    pub fn cdn_add_origin_bytes(&self, zone_id: u64, bytes: u64, now: u64) -> Result<()> {
        self.cdn_change_usage(zone_id, &cdn_month(now).name, |row| {
            row.origin = row.origin.saturating_add(bytes);
        })
    }

    /// `zone_id`'s row for `month`.
    pub fn cdn_usage(&self, zone_id: u64, month: &str) -> Result<CdnUsageRow> {
        let txn = self.db.begin_read()?;
        Ok(
            match txn
                .open_table(CDN_USAGE)?
                .get(usage_key(zone_id, month).as_str())?
            {
                Some(v) => {
                    serde_json::from_slice(v.value()).context("a CDN usage row can't be read")?
                }
                None => Default::default(),
            },
        )
    }

    /// Every month `owner` used the CDN in, newest first, over every zone it ever had. A month
    /// with a record that can't be read, or in a zone that may have been theirs and whose row
    /// can't be read, is [`CdnMonth::incomplete`].
    pub fn cdn_months(&self, owner: &CdnOwner) -> Result<Vec<CdnMonth>> {
        let (rows, bad) = self.cdn_zones_and_damaged()?;
        // One that is another project's now was never theirs.
        let maybe =
            (bad.into_iter()).filter(|(_, of)| of.as_ref().is_none_or(|p| *p == owner.project_id));
        let maybe = maybe.map(|(zone, _)| (zone, false));
        let zones = rows.into_iter().filter(|r| {
            Some(owner)
                == match &r.state {
                    CdnZoneState::Free => None,
                    CdnZoneState::Assigned(a) => Some(&a.owner),
                    CdnZoneState::Retiring(t) => Some(&t.owner),
                    CdnZoneState::Parked { owner, .. } => owner.as_ref(),
                }
        });
        let txn = self.db.begin_read()?;
        let t = txn.open_table(CDN_USAGE)?;
        let mut months: BTreeMap<String, CdnMonth> = BTreeMap::new();
        for (zone, theirs) in zones.map(|r| (r.zone_id, true)).chain(maybe) {
            let (from, to) = (usage_key(zone, ""), usage_key(zone, "~"));
            for e in t.range(from.as_str()..to.as_str())? {
                let (k, v) = e?;
                let name = k.value().rsplit('|').next().unwrap_or_default();
                let m = months.entry(name.into()).or_default();
                m.month = name.into();
                let row = match serde_json::from_slice::<CdnUsageRow>(v.value()) {
                    Ok(row) if theirs => row,
                    _ => {
                        m.incomplete = true;
                        continue;
                    }
                };
                m.delivered_bytes = m.delivered_bytes.saturating_add(row.delivered);
                m.origin_bytes = m.origin_bytes.saturating_add(row.origin);
                for (r, n) in row.by_region {
                    let sum = m.by_region.entry(r).or_default();
                    *sum = sum.saturating_add(n);
                }
            }
        }
        let mut out: Vec<CdnMonth> = months.into_values().rev().collect();
        for m in &mut out {
            m.cost_micro_usd = cost_micro_usd(&m.by_region);
        }
        Ok(out)
    }

    /// What `owner` has spent of its budget in the month `now` is in.
    pub fn cdn_spent(&self, owner: &CdnOwner, now: u64) -> Result<CdnMonth> {
        let month = cdn_month(now).name;
        let mut months = self.cdn_months(owner)?.into_iter();
        Ok(months.find(|m| m.month == month).unwrap_or(CdnMonth {
            month,
            ..Default::default()
        }))
    }
}
