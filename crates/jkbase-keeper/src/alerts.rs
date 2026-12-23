//! What a person must hear about the copies themselves (design: no new copy for two days, no
//! good one for ten, a copy found bad, copies arriving for a retired item). An item that never
//! had a copy isn't in any bucket, so the server's late-copy check covers that.

use crate::notes::Notes;
use crate::rules::Plan;
use crate::view::{DAY, Inventory};
use jkbase_backup::report::{Alert, Subject};

const NO_NEW: u64 = 2 * DAY;
const NO_GOOD: u64 = 10 * DAY;
/// Listed in a report, which is as many as the server remembers; the rest are counted.
pub const MOST: usize = 2000;

/// The items' order wherever there isn't room for all: those this program has known to be good
/// the longest first. Whoever takes the server over can make up any number of items, but none
/// that was there before.
pub fn by_standing(plan: &Plan, notes: &Notes) -> Vec<Subject> {
    let mut all: Vec<Subject> = plan.items.keys().copied().collect();
    all.sort_by_key(|s| (notes.since.get(s).copied().unwrap_or(u64::MAX), *s));
    all
}

/// Only for a complete listing: in a partial one every item could look late. The first
/// [`MOST`], and in words how many there are if that isn't all.
pub fn about_copies(
    inv: &Inventory,
    plan: &Plan,
    notes: &Notes,
    now: u64,
) -> (Vec<Alert>, Option<String>) {
    let mut out = Vec::new();
    // Notes ignored, no new copy, no good copy, bad copies.
    let mut counts = [0u64; 4];
    let mut tell = |kind: usize, alert: Alert| {
        counts[kind] += 1;
        if out.len() < MOST {
            out.push(alert);
        }
    };
    for subject in by_standing(plan, notes) {
        let item = &plan.items[&subject];
        if item.retired.is_some() {
            continue;
        }
        if item.note_ignored {
            tell(0, Alert::NoteIgnored { subject });
        }
        let uploaded = |i: u32| inv.copies[i as usize].at.uploaded;
        let (Some(&oldest), Some(&newest)) = (item.copies.first(), item.copies.last()) else {
            continue;
        };
        if uploaded(newest) + NO_NEW < now {
            let last_unix = uploaded(newest);
            tell(1, Alert::NoNewCopy { subject, last_unix });
        }
        let last_good_unix = item.newest_good.map(uploaded);
        if last_good_unix.unwrap_or(uploaded(oldest)) + NO_GOOD < now {
            let alert = Alert::NoGoodCopy {
                subject,
                last_good_unix,
            };
            tell(2, alert);
        }
        // The ones that matter: newer than what would be restored. Only the newest of them, or
        // one item could fill the report; the verdicts have them all.
        let newer = item.copies.iter().rev();
        let bad = newer
            .take_while(|i| Some(**i) != item.newest_good)
            .map(|i| &inv.copies[*i as usize].name)
            .find(|name| {
                let checked = notes.copies.get(name).and_then(|n| n.checked.as_ref());
                checked.is_some_and(|c| !c.good)
            });
        if let Some(copy) = bad.cloned() {
            tell(3, Alert::BadCopy { subject, copy });
        }
    }
    let all: u64 = counts.iter().sum();
    let [ignored, no_new, no_good, bad] = counts;
    let known = plan.items.keys().filter(|s| notes.since.contains_key(s));
    let more = (all > out.len() as u64).then(|| {
        format!(
            "{all} alerts about items, of which the report lists {MOST}, those of items known the \
             longest first: {no_new} have no new copy, {no_good} no good one, {bad} a bad one, \
             {ignored} new copies after their retire note; {} items of {} ever had a good copy",
            known.count(),
            plan.items.len()
        )
    });
    (out, more)
}
