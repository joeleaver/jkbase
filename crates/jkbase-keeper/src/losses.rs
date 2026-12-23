//! Copies seen without files they name, by the listing alone, between one check and the next.
//! The server is told that such a copy is bad as of the run that saw it, and ignores any verdict
//! no newer than that. So when the files are back, the old check's word is worth nothing there:
//! only a new check can make the copy good again, whatever its age. Until one ends, it is told
//! bad as of the last run that saw it so.
//!
//! It is due for that check from the first run that sees it whole, and its item takes its turn in
//! the line like any other: were it to go first, files that come and go could keep everyone
//! else's copies from ever being checked.
//!
//! What is kept and deleted goes by the checks; but while a copy is told bad for a loss, an older
//! one that is told good is kept as well ([`crate::rules`]).

use crate::due::{self, Depth, WEEK};
use crate::notes::{Checked, Lost, Notes};
use crate::rules::Item;
use crate::view::{Inventory, Side};
use jkbase_backup::report::{CopyName, KeeperReport, clean_why};

/// Note what this listing, a whole one, shows to be lost of copies a person may take for good.
/// Without a time `now` to rely on it is dated just after the check it overrules: one from the
/// future would outlast every check to come.
pub fn note(n: &mut Notes, inv: &Inventory, now: Option<u64>) {
    for c in inv.copies.iter().filter(|c| c.side == Side::Nightly) {
        let Some(known) = n.copies.get(&c.name) else {
            continue;
        };
        let good = known.checked.as_ref().filter(|c| c.good);
        if (known.lost.is_some() || good.is_some())
            && let Some(why) = inv.fault(c)
        {
            let at = now.unwrap_or(good.map_or(0, |c| c.unix + 1));
            seen(n, &c.name, at, &why);
        }
    }
}

/// `copy` lacks something now.
pub fn seen(n: &mut Notes, copy: &CopyName, now: u64, why: &str) {
    let lost = &mut n.copies.entry(copy.clone()).or_default().lost;
    let was = lost.as_ref();
    *lost = Some(Lost {
        // The clock may have been put back a little since.
        seen: was.map_or(now, |l| l.seen.max(now)),
        tried: was.and_then(|l| l.tried),
        why: clean_why(why),
    });
}

/// What the last report calls bad the server does too, and it may have been for a loss. Where
/// the notes know of nothing as late (they are lost, or that run couldn't save them), a new
/// check tells.
pub fn recall(n: &mut Notes, last: &KeeperReport) {
    for v in last.verdicts.iter().filter(|v| !v.good) {
        let known = n.copies.get(&v.copy).is_some_and(|k| {
            let checked = k.checked.as_ref().map(|c| c.unix);
            checked.max(k.lost.as_ref().map(|l| l.seen)) >= Some(v.checked_unix)
        });
        if !known {
            let why = v.why.as_deref().unwrap_or_default();
            seen(n, &v.copy, v.checked_unix, why);
        }
    }
}

/// Note that a check of `copy` begins at `now`, before it can get the run killed; or, with what
/// this returned, that it was none after all.
pub fn tried(n: &mut Notes, copy: &CopyName, at: Option<u64>) -> Option<u64> {
    let lost = n.copies.get_mut(copy)?.lost.as_mut()?;
    std::mem::replace(&mut lost.tried, at)
}

/// The copy of `item` to check at `now`, if any is due: [`due::next`], and besides, each that is
/// whole again. Those come after the item's others. But one that has waited a week goes before
/// them, no more than one a week, so that neither can keep the other from its check for good.
pub fn next(inv: &Inventory, item: &Item, n: &Notes, now: u64) -> Option<(u32, Depth)> {
    let other = due::next(inv, item, n, now);
    if item.retired.is_some() {
        return other;
    }
    let lost = |i: &u32| n.copies.get(&inv.copies[*i as usize].name)?.lost.as_ref();
    let since = |l: &Lost| l.tried.unwrap_or(0).max(l.seen);
    let back = item.copies.iter().rev().filter_map(|i| {
        let c = &inv.copies[*i as usize];
        // A verdict of a time before the loss would change nothing.
        let l = lost(i).filter(|l| l.seen < now)?;
        (!c.late && !c.gone && inv.fault(c).is_none()).then_some((*i, l))
    });
    // One tried in this very run was cut short, and goes on.
    let Some((i, l)) = back.min_by_key(|(_, l)| (l.tried != Some(now), since(l))) else {
        return other;
    };
    // Without the tries of the item's due copy: it may be tried daily, and have lost a file too.
    let due = other.map(|(o, _)| o);
    let backs = item.copies.iter().filter(|c| Some(**c) != due);
    let last = backs.filter_map(lost).filter_map(|l| l.tried);
    let waited = since(l).max(last.max().unwrap_or(0)) + WEEK <= now;
    match other {
        Some(o) if !waited && l.tried != Some(now) => Some(o),
        _ => Some((i, Depth::Whole)),
    }
}

/// The notes as a report tells them. A copy that seems to have lost something, in a listing that
/// isn't whole and so doesn't say, has no verdict.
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
        } else if note.checked.as_ref().is_some_and(|c| c.good) && inv.fault(c).is_some() {
            note.checked = None;
        }
    }
    out
}
