//! What a person must hear about the copies themselves (design: no new copy for two days, no
//! good one for ten, a copy found bad, copies arriving for a retired item). An item that never
//! had a copy isn't in any bucket, so the server's late-copy check covers that.

use crate::notes::Notes;
use crate::rules::Plan;
use crate::view::{DAY, Inventory};
use jkbase_backup::report::Alert;

const NO_NEW: u64 = 2 * DAY;
const NO_GOOD: u64 = 10 * DAY;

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
