//! Which copy of an item is to be checked next, if any. Indexes and the control store: every
//! nightly copy. Databases, disks and mail: the first copy, then weekly, as opening one costs
//! far more. After a bad one, the unchecked ones before it, and the newest again every day until
//! it is good.
//!
//! While the notes are being rebuilt nothing may be deleted, so retired items are checked too,
//! until each item has a good copy or all of its copies have been looked at.

use crate::checker::CopyKind;
use crate::notes::{Checked, Notes};
use crate::rules::{Item, Plan};
use crate::view::{CopyView, DAY, Inventory};
use jkbase_backup::ItemKind;

/// A little under a week and a day, so that a run starting earlier than the last isn't too soon.
pub const WEEK: u64 = 7 * DAY - DAY / 2;
const NEXT_DAY: u64 = DAY - DAY / 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Open it, for a verdict.
    Whole,
    /// Only read back its parts that are new: a mail copy between two weekly checks.
    Parts,
}

/// The copy of `item` to check at `now`.
pub fn next(inv: &Inventory, item: &Item, notes: &Notes, now: u64) -> Option<(u32, Depth)> {
    let copy = |i: u32| &inv.copies[i as usize];
    let checked = |i: u32| -> Option<&Checked> {
        let n = notes.copies.get(&copy(i).name)?;
        n.checked.as_ref()
    };
    // A copy that arrived during the run is tomorrow's.
    let usable = |i: &&u32| !copy(**i).late && !copy(**i).gone;
    let copies: Vec<u32> = item.copies.iter().filter(usable).copied().collect();
    let newest = *copies.last()?;
    let unchecked = || copies.iter().rev().copied().find(|i| checked(*i).is_none());
    let whole = |i: u32| Some((i, Depth::Whole));
    if item.retired.is_some() {
        let wanted = notes.rebuilding && item.newest_good.is_none();
        return unchecked().filter(|_| wanted).and_then(whole);
    }
    let Some(good) = item.newest_good else {
        // Nothing to rely on: the newest nobody looked at, then the newest again.
        return unchecked()
            .or_else(|| older(checked(newest), NEXT_DAY, now).then_some(newest))
            .and_then(whole);
    };
    // After a bad one, back through whatever nobody looked at since the good one: a newer copy
    // that opens must not age out unseen behind it.
    let since = || copies.iter().rev().copied().take_while(|i| *i != good);
    let bad_since = since().any(|i| checked(i).is_some_and(|c| !c.good));
    if bad_since && let Some(i) = since().find(|i| checked(*i).is_none()) {
        return whole(i);
    }
    let every = matches!(
        copy(newest).kind,
        CopyKind::ControlStore | CopyKind::Item(ItemKind::Files)
    );
    let due = match checked(newest) {
        None => every || older(checked(good), WEEK, now),
        Some(c) => older(Some(c), if c.good { WEEK } else { NEXT_DAY }, now),
    };
    if due {
        return whole(newest);
    }
    if older(checked(good), WEEK, now) {
        return whole(good);
    }
    let mail = copy(newest).kind == CopyKind::Item(ItemKind::Mail);
    (mail && checked(newest).is_none()).then_some((newest, Depth::Parts))
}

fn older(c: Option<&Checked>, than: u64, now: u64) -> bool {
    c.is_none_or(|c| c.unix + than <= now)
}

/// Whether every item has been checked again, so that the notes can be relied on: each has a
/// good copy, or none of its copies is unchecked.
pub fn all_checked(inv: &Inventory, plan: &Plan, notes: &Notes) -> bool {
    let checked = |c: &CopyView| {
        let n = notes.copies.get(&c.name);
        n.is_some_and(|n| n.checked.is_some())
    };
    plan.items.values().any(|i| !i.copies.is_empty())
        && plan.items.values().all(|item| {
            let copies = || item.copies.iter().map(|i| &inv.copies[*i as usize]);
            item.newest_good.is_some() || copies().filter(|c| !c.gone).all(checked)
        })
}
