//! Large deletions: they go through without asking, but a person hears of one the same day, up
//! to 30 days before anything is deleted (design, "What the keeper trusts").
//!
//! Each day the keeper compares the newest good copies with yesterday's. What yesterday's named
//! and today's don't is newly due to go: a retired item whole, and the parts of a live one that
//! its newest good copy no longer names. A main file (index, tree, tar) is replaced every
//! night, so a new one in place of an old one is no deletion; only its shrinking counts.
//!
//! An email is due when that is over 10% of yesterday's items or bytes, or over twice the usual
//! day's growth: the mean over the last 30 days, once there are [`MIN_HISTORY`] days of it, and
//! never taken as less than 1% of what is kept, or any deletion in a quiet week would count.

use crate::rules::{Item, Plan};
use crate::view::{DAY, Inventory};
use jkbase_backup::report::{Email, Subject};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};

const MIN_HISTORY: usize = 7;
const HISTORY: usize = 30;
/// Item ids listed in the email; the report's verdicts and the log have the rest.
const SHOWN: usize = 20;

/// One part version, in 16 bytes (`crate::notes::part_id`), and its size.
pub type Part = ([u8; 16], u64);

/// What the newest good copies held at the last count.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Baseline {
    /// Sorted.
    pub parts: Vec<Part>,
    /// Each item's main file size.
    pub mains: BTreeMap<Subject, u64>,
}

/// Bytes that newly entered the newest good copies, per counted day; newest last.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Growth {
    pub days: VecDeque<u64>,
    /// The day (Unix days) of the last count. A second run that day counts nothing, so what it
    /// finds is still in the next day's, and there is one email a day.
    pub counted: Option<u64>,
}

impl Baseline {
    fn bytes(&self) -> u64 {
        self.parts.iter().map(|p| p.1).sum::<u64>() + self.mains.values().sum::<u64>()
    }
}

/// What the newest good copy (or the last that ever was) of every live item holds now.
pub fn current(inv: &Inventory, plan: &Plan) -> Baseline {
    let mut b = Baseline::default();
    for (subject, item) in live(plan) {
        let Some(i) = item.newest_good.or(item.fallback) else {
            continue;
        };
        let c = &inv.copies[i as usize];
        let main = c.main.map(|m| inv.files[m as usize].at.size);
        b.mains.insert(*subject, main.unwrap_or(c.at.size));
        for f in inv.named_by(c).filter(|f| Some(*f) != c.main) {
            let f = &inv.files[f as usize];
            b.parts
                .push((crate::notes::part_id(&f.id, &f.at.version), f.at.size));
        }
    }
    b.parts.sort_unstable();
    b.parts.dedup();
    b
}

fn live(plan: &Plan) -> impl Iterator<Item = (&Subject, &Item)> {
    plan.items.iter().filter(|(_, i)| i.retired.is_none())
}

/// Bytes in `a` that aren't in `b` (both sorted).
fn only_in(a: &[Part], b: &[Part]) -> u64 {
    let gone = a.iter().filter(|p| b.binary_search(p).is_err());
    gone.map(|p| p.1).sum()
}

/// Compare `was` (`None` on the first count) with `is` at `now`: the day's email if one is due,
/// and `growth` brought up to date. `None` if this day has been counted: then the baseline must
/// stay as it is. The email names the items known the longest first (`since`): made-up ones
/// retired with them mustn't hide them.
pub fn count(
    was: Option<&Baseline>,
    is: &Baseline,
    growth: &mut Growth,
    since: &HashMap<Subject, u64>,
    now: u64,
) -> Option<Option<Email>> {
    let today = now / DAY;
    if growth.counted.is_some_and(|d| d >= today) {
        return None;
    }
    growth.counted = Some(today);
    let Some(was) = was else {
        return Some(None);
    };
    let mut gone: Vec<Subject> = was
        .mains
        .keys()
        .filter(|s| !is.mains.contains_key(s))
        .copied()
        .collect();
    gone.sort_by_key(|s| (since.get(s).copied().unwrap_or(u64::MAX), *s));
    let shrunk: u64 = was
        .mains
        .iter()
        .map(|(s, size)| size.saturating_sub(is.mains.get(s).copied().unwrap_or(0)))
        .sum();
    let bytes = shrunk + only_in(&was.parts, &is.parts);
    let (all_items, all_bytes) = (was.mains.len() as u64, was.bytes());
    let usual = (growth.days.len() >= MIN_HISTORY).then(|| {
        let mean = growth.days.iter().sum::<u64>() / growth.days.len() as u64;
        mean.max(all_bytes / 100)
    });
    let new_mains: u64 = is
        .mains
        .iter()
        .map(|(s, size)| size.saturating_sub(was.mains.get(s).copied().unwrap_or(0)))
        .sum();
    growth
        .days
        .push_back(new_mains + only_in(&is.parts, &was.parts));
    while growth.days.len() > HISTORY {
        growth.days.pop_front();
    }
    let mut why = Vec::new();
    if gone.len() as u64 * 10 > all_items {
        why.push("over 10% of the items");
    }
    if bytes > all_bytes / 10 {
        why.push("over 10% of the bytes");
    }
    if usual.is_some_and(|u| bytes > 2 * u) {
        why.push("over twice the usual day's growth");
    }
    Some((!why.is_empty()).then(|| email(&gone, bytes, (all_items, all_bytes), &why, now)))
}

fn email(gone: &[Subject], bytes: u64, all: (u64, u64), why: &[&str], now: u64) -> Email {
    let mib = |b: u64| format!("{}.{} MiB", b >> 20, ((b & 0xf_ffff) * 10) >> 20);
    let date = |t: u64| {
        let (y, m, d) = date(t / DAY);
        format!("{y}-{m:02}-{d:02}")
    };
    let mut body = format!(
        "On {} the backup keeper found much more than usual newly due to be deleted:\n\n\
         - {} of {} items, and {} of {}\n- that is {}\n\n\
         What changed in the last day doesn't go before {}; what changed earlier, while no \
         copies came or the keeper didn't run, may go sooner, some of it today. If this is a \
         mistake or a break-in, set \
         `deletion = false` in the keeper's config now: locks are still extended, and nothing \
         is deleted while you look (docs/keeper.md).\n",
        date(now),
        gone.len(),
        all.0,
        mib(bytes),
        mib(all.1),
        why.join(", and "),
        date(now + 29 * DAY),
    );
    if !gone.is_empty() {
        body.push_str("\nItems that were retired:\n");
        for s in gone.iter().take(SHOWN) {
            match s {
                Subject::Item(id) => body.push_str(&format!("- {id}\n")),
                Subject::ControlStore => body.push_str("- the control store\n"),
            }
        }
        if gone.len() > SHOWN {
            body.push_str(&format!("- and {} more\n", gone.len() - SHOWN));
        }
    }
    Email {
        subject: format!(
            "jkbase backups: {} items, {} newly due for deletion",
            gone.len(),
            mib(bytes)
        ),
        body,
    }
}

/// Unix days to a civil date (Howard Hinnant's algorithm), to spare a calendar dependency.
fn date(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    (y, m, doy - (153 * mp + 2) / 5 + 1)
}

#[cfg(test)]
#[path = "growth_tests.rs"]
mod tests;
