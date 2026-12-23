//! Which copy of an item is to be checked next, if any. Indexes and the control store: every
//! nightly copy. Databases, disks and mail: the first copy, then weekly, as opening one costs
//! far more. After a bad one, the unchecked ones before it, and the newest again every day until
//! it is good.
//!
//! While the notes are being rebuilt nothing may be deleted, so retired items are checked too,
//! until each item has a good copy or all of its copies have been looked at.
//!
//! **A copy whose check never ends in a verdict** (it hangs, it needs more memory than there is)
//! gives way to the item's others: of those without one, the longest untried goes next. It is
//! never taken as looked at on its own account, however often it was tried: a person reads of it
//! every day ([`crate::alerts::unsure`]), and mends the check or gives the copy up in
//! `discard_records`.

use crate::checker::CopyKind;
use crate::notes::{Checked, Notes};
use crate::rules::{Item, Plan};
use crate::view::{CopyView, DAY, Inventory};
use jkbase_backup::ItemKind;

/// A little under a week and a day, so that a run starting earlier than the last isn't too soon.
const WEEK: u64 = 7 * DAY - DAY / 2;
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
    let last_unsure = |i: u32| {
        let n = notes.copies.get(&copy(i).name);
        n.and_then(|n| n.unsure.as_ref()).map(|u| u.last)
    };
    // A copy that arrived during the run is tomorrow's. One given up isn't tried in vain again.
    let usable = |i: &u32| {
        let c = copy(*i);
        let given_up = c.discarded && last_unsure(*i).is_some();
        !(c.late || c.gone || given_up)
    };
    let copies: Vec<u32> = item.copies.iter().copied().filter(usable).collect();
    let newest = *copies.last()?;
    // The first of the least: the newest, among those never tried.
    let untried = |of: &[u32]| {
        let none = of.iter().rev().copied().filter(|i| checked(*i).is_none());
        none.min_by_key(|i| last_unsure(*i))
    };
    let unchecked = || untried(&copies);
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
    let place = |i: u32| item.copies.iter().position(|o| *o == i);
    let first = copies.partition_point(|i| place(*i) <= place(good));
    let since = &copies[first..];
    let bad_since = since.iter().any(|i| checked(*i).is_some_and(|c| !c.good));
    if bad_since && let Some(i) = untried(since) {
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
/// good copy, or none of its copies is unchecked but those a person gave up.
pub fn all_checked(inv: &Inventory, plan: &Plan, notes: &Notes) -> bool {
    let checked = |c: &CopyView| {
        let n = notes.copies.get(&c.name);
        c.discarded || n.is_some_and(|n| n.checked.is_some())
    };
    plan.items.values().any(|i| !i.copies.is_empty())
        && plan.items.values().all(|item| {
            let copies = || item.copies.iter().map(|i| &inv.copies[*i as usize]);
            item.newest_good.is_some() || copies().filter(|c| !c.gone).all(checked)
        })
}
