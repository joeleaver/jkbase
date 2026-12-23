//! Copies seen without files they name, by the listing alone, between one check and the next.
//! The server is told that such a copy is bad as of the run that saw it, and ignores any verdict
//! no newer than that. So when the files are back, the old check's word is worth nothing there:
//! only a new check can make the copy good again, whatever its age. Until one ends, it is told
//! bad as of the last run that saw it so.
//!
//! For telling and checking only: what is kept and deleted goes by the checks.

use crate::due::{self, Depth};
use crate::notes::{Checked, Lost, Notes};
use crate::rules::Item;
use crate::view::{DAY, Inventory, Side};
use jkbase_backup::report::{CopyName, KeeperReport, Subject, clean_why};
use std::collections::HashSet;

/// Passed over this long, a copy that is whole again has its item's next turn once more.
const WAIT: u64 = 7 * DAY;

/// Note what this listing, a whole one, shows to be lost of copies a person may take for good.
/// Whether there was any: it is to be saved before it is told, or a run killed in between would
/// leave the server with a verdict nobody knows to correct.
pub fn note(n: &mut Notes, inv: &Inventory, now: u64) -> bool {
    let mut any = false;
    for c in inv.copies.iter().filter(|c| c.side == Side::Nightly) {
        let known = n.copies.get(&c.name);
        let told = known.is_some_and(|k| k.lost.is_some() || k.checked.as_ref().is_some_and(good));
        if told && let Some(why) = inv.fault(c) {
            seen(n, &c.name, now, &why);
            any = true;
        }
    }
    any
}

fn good(c: &Checked) -> bool {
    c.good
}

/// `copy` lacks something now.
pub fn seen(n: &mut Notes, copy: &CopyName, now: u64, why: &str) {
    let lost = &mut n.copies.entry(copy.clone()).or_default().lost;
    // The clock may have been put back a little since.
    let seen = lost.as_ref().map_or(now, |l| l.seen.max(now));
    *lost = Some(Lost {
        seen,
        tried: None,
        why: clean_why(why),
    });
}

/// After lost notes, from the last report: what it calls bad the server does too, and it may
/// have been for a loss. A new check tells.
pub fn recall(n: &mut Notes, last: &KeeperReport) {
    for v in last.verdicts.iter().filter(|v| !v.good) {
        let why = v.why.as_deref().unwrap_or_default();
        seen(n, &v.copy, v.checked_unix, why);
    }
}

/// A check of `copy` begins at `now`: should it come to nothing, or get the run killed, the
/// copy isn't the first in line again. (`later`: it was only cut short, and may go on today.)
pub fn trying(n: &mut Notes, copy: &CopyName, now: u64, later: bool) {
    let lost = n.copies.get_mut(copy).and_then(|c| c.lost.as_mut());
    if let Some(l) = lost {
        l.tried = Some(now - u64::from(later));
    }
}

/// Items with a copy that is whole again and hasn't been tried since: ahead of all others.
pub fn ahead(inv: &Inventory, n: &Notes) -> HashSet<Subject> {
    let new = |i: &u32| {
        let c = &inv.copies[*i as usize];
        let lost = n.copies.get(&c.name).and_then(|k| k.lost.as_ref());
        lost.is_some_and(|l| l.tried.is_none()) && inv.fault(c).is_none()
    };
    let all = (0..inv.copies.len() as u32).filter(new);
    all.map(|i| inv.copies[i as usize].subject).collect()
}

/// The copy of `item` to check at `now`: [`due::next`], and besides, each that is whole again.
/// Its first try comes before the item's others; after that it waits for them, but no longer
/// than [`WAIT`], so that neither can keep the other from its check for good.
pub fn next(inv: &Inventory, item: &Item, n: &Notes, now: u64) -> Option<(u32, Depth)> {
    let other = due::next(inv, item, n, now);
    if item.retired.is_some() {
        return other;
    }
    let back = item.copies.iter().rev().filter_map(|i| {
        let c = &inv.copies[*i as usize];
        let lost = n.copies.get(&c.name)?.lost.as_ref()?;
        // Once a run. And a verdict of a time before the loss would change nothing.
        let due = lost.seen < now && lost.tried.is_none_or(|t| t < now);
        (due && !c.late && !c.gone && inv.fault(c).is_none()).then_some((*i, lost.tried))
    });
    let Some((i, tried)) = back.min_by_key(|(_, tried)| tried.unwrap_or(0)) else {
        return other;
    };
    let waited = tried.is_none_or(|t| t + WAIT <= now);
    match other {
        Some((o, Depth::Whole)) if !waited => Some((o, Depth::Whole)),
        _ => Some((i, Depth::Whole)),
    }
}

/// The notes as a report tells them. A copy the listing shows to have lost something, with that
/// not noted (no whole listing, no time to rely on, no room for the notes), has no verdict.
pub fn as_listed(notes: &Notes, inv: &Inventory) -> Notes {
    let mut out = notes.clone();
    for c in inv.copies.iter().filter(|c| c.side == Side::Nightly) {
        let Some(note) = out.copies.get_mut(&c.name) else {
            continue;
        };
        if let Some(l) = &note.lost {
            note.checked = Some(Checked {
                good: false,
                unix: l.seen,
                why: Some(l.why.clone()),
            });
        } else if note.checked.as_ref().is_some_and(good) && inv.fault(c).is_some() {
            note.checked = None;
        }
    }
    out
}
