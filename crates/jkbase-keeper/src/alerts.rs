//! What a person must hear about the copies themselves (design: no new copy for two days, no
//! good one for ten, a copy found bad, copies arriving for a retired item). An item that never
//! had a copy isn't in any bucket, so the server's late-copy check covers that.

use crate::notes::Notes;
use crate::rules::{NAMED, Plan};
use crate::view::{DAY, Inventory, at};
use jkbase_backup::report::Alert;

const NO_NEW: u64 = 2 * DAY;
const NO_GOOD: u64 = 10 * DAY;

/// Copies whose last checks came to nothing, in words, the first [`NAMED`] by name: every day,
/// whether or not one was tried today. Only those that matter: none newer is good, and somebody
/// still waits for a verdict.
pub fn unsure(inv: &Inventory, plan: &Plan, notes: &Notes, now: u64) -> Vec<String> {
    let mut out = Vec::new();
    for item in plan.items.values() {
        if item.retired.is_some() && (!notes.rebuilding || item.newest_good.is_some()) {
            continue;
        }
        for i in item.copies.iter().rev() {
            let c = &inv.copies[*i as usize];
            let unsure = notes.copies.get(&c.name).and_then(|n| n.unsure.as_ref());
            if let Some(u) = unsure.filter(|_| !c.gone && !c.discarded) {
                let name = at(&c.name.record, &c.name.version_id);
                let days = now.saturating_sub(u.since) / DAY;
                let long = match days {
                    0 => String::new(),
                    _ => format!("; no check of it has come to an end for {days} days"),
                };
                out.push(format!("{name} couldn't be checked: {}{long}", u.why));
            }
            if Some(*i) == item.newest_good {
                break;
            }
        }
    }
    if out.len() > NAMED {
        let more = out.len() - NAMED;
        out.truncate(NAMED);
        out.push(format!("{more} more copies couldn't be checked"));
    }
    out
}

/// Only for a complete listing: in a partial one every item could look late.
pub fn about_copies(inv: &Inventory, plan: &Plan, notes: &Notes, now: u64) -> Vec<Alert> {
    let mut out = Vec::new();
    for (&subject, item) in &plan.items {
        if item.retired.is_some() {
            continue;
        }
        if item.note_ignored {
            out.push(Alert::NoteIgnored { subject });
        }
        let uploaded = |i: u32| inv.copies[i as usize].at.uploaded;
        let (Some(&oldest), Some(&newest)) = (item.copies.first(), item.copies.last()) else {
            continue;
        };
        if uploaded(newest) + NO_NEW < now {
            out.push(Alert::NoNewCopy {
                subject,
                last_unix: uploaded(newest),
            });
        }
        let last_good_unix = item.newest_good.map(uploaded);
        if last_good_unix.unwrap_or(uploaded(oldest)) + NO_GOOD < now {
            out.push(Alert::NoGoodCopy {
                subject,
                last_good_unix,
            });
        }
        // The ones that matter: newer than what would be restored.
        let newer = item.copies.iter().rev();
        for i in newer.take_while(|i| Some(**i) != item.newest_good) {
            let copy = &inv.copies[*i as usize].name;
            let checked = notes.copies.get(copy).and_then(|n| n.checked.as_ref());
            if checked.is_some_and(|c| !c.good) {
                out.push(Alert::BadCopy {
                    subject,
                    copy: copy.clone(),
                });
            }
        }
    }
    out
}
