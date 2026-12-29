//! Which copy of an item is to be checked next, if any. Indexes and the control store: every
//! nightly copy. Databases, disks and mail: the first copy, then weekly, as opening one costs
//! far more. After a bad one, the unchecked ones before it, and the newest again every day until
//! it is good.
//!
//! While the notes are being rebuilt nothing may be deleted, so retired items are checked too,
//! until each item has had its turn ([`settled`]).
//!
//! **A check that comes to nothing** says nothing of the copy, whether its cause passes (no
//! memory just then) or lasts (it hangs). So on such a day a second copy of the item has its
//! turn: of those without a verdict, the one that has waited longest. New copies arrive daily,
//! and without this each would take the item's one try from an older one that is sound. If time
//! ran out before that second turn, it comes first in the next one. Two such checks a day are all
//! an item gets. No copy is ever taken as looked at for being tried often: while the item has no
//! good one they are all kept ([`Item::held`]), and a person reads of it every day
//! ([`crate::alerts::unsure`]).

use crate::checker::CopyKind;
use crate::notes::{Checked, Notes, Unsure};
use crate::rules::{Item, Plan};
use crate::view::{CopyView, DAY, Inventory};
use jkbase_backup::ItemKind;

/// A little under a week and a day, so that a run starting earlier than the last isn't too soon.
pub const WEEK: u64 = 7 * DAY - DAY / 2;
const NEXT_DAY: u64 = DAY - DAY / 4;
/// How often every body of a mail copy is read ([`full`]).
const MONTH: u64 = 28 * DAY;

/// Checks of one item that may come to nothing in one run.
const UNSURE_A_DAY: usize = 2;

/// What the notes say of an item's copies, for one run: `now` is its start, and marks its tries.
struct Tries<'a> {
    inv: &'a Inventory,
    notes: &'a Notes,
    now: u64,
}

impl Tries<'_> {
    fn copy(&self, i: u32) -> &CopyView {
        &self.inv.copies[i as usize]
    }

    fn checked(&self, i: u32) -> Option<&Checked> {
        let n = self.notes.copies.get(&self.copy(i).name)?;
        n.checked.as_ref()
    }

    fn unsure(&self, i: u32) -> Option<&Unsure> {
        let n = self.notes.copies.get(&self.copy(i).name)?;
        n.unsure.as_ref()
    }

    fn tried_now(&self, i: u32) -> bool {
        self.unsure(i).is_some_and(|u| u.last == self.now)
    }

    /// Of those in `of` without a verdict, the one untried for longest, since it came if never.
    fn longest(&self, of: &[u32]) -> Option<u32> {
        let open = of.iter().copied().filter(|i| self.checked(*i).is_none());
        open.filter(|i| !self.tried_now(*i))
            .min_by_key(|i| match self.unsure(*i) {
                Some(u) => u.last,
                None => self.copy(*i).at.uploaded,
            })
    }

    /// The first of a run: the newest nobody has tried, unless the longest waiting was to have
    /// the last run's second turn and didn't get it.
    fn first(&self, of: &[u32]) -> Option<u32> {
        let longest = self.longest(of)?;
        let open = || {
            of.iter()
                .rev()
                .copied()
                .filter(|i| self.checked(*i).is_none())
        };
        let newest = open().next()?;
        if self.unsure(newest).is_some() || self.passed_over(open()) {
            return Some(longest);
        }
        Some(newest)
    }

    /// Whether the last try was of the newest copy there was, and of no other. `open` is newest
    /// first.
    fn passed_over(&self, open: impl Iterator<Item = u32> + Clone) -> bool {
        let Some(last) = open
            .clone()
            .filter_map(|i| self.unsure(i))
            .map(|u| u.last)
            .max()
        else {
            return false;
        };
        let mut then = open.filter(|i| self.copy(*i).at.uploaded <= last);
        let tried = |i: u32| self.unsure(i).is_some_and(|u| u.last == last);
        then.next().is_some_and(tried) && !then.any(tried)
    }
}

/// The copy of `item` to check next in the run that began at `now`.
pub fn next(inv: &Inventory, item: &Item, notes: &Notes, now: u64) -> Option<u32> {
    let t = Tries { inv, notes, now };
    // A copy that arrived during the run is tomorrow's. One given up isn't tried in vain again.
    let usable = |i: &u32| {
        let c = t.copy(*i);
        let given_up = c.discarded && t.unsure(*i).is_some();
        !(c.late || c.gone || given_up)
    };
    let copies: Vec<u32> = item.copies.iter().copied().filter(usable).collect();
    let newest = *copies.last()?;
    let since = &copies[after(item, item.newest_good, &copies)..];

    let unsure = item.copies.iter().filter(|i| t.tried_now(**i)).count();
    if unsure >= UNSURE_A_DAY {
        return None;
    }
    if unsure > 0 {
        // Back to the one told good: one that lost a file since may be what came to nothing.
        let since = &copies[after(item, item.told_good, &copies)..];
        // Found today: that will do.
        let good = item.told_good.and_then(|i| t.checked(i));
        let wanted = item.retired.is_none() || (notes.rebuilding && good.is_none());
        let wanted = wanted && good.is_none_or(|c| c.unix != now);
        return t.longest(since).filter(|_| wanted);
    }
    if item.retired.is_some() {
        let wanted = notes.rebuilding && item.newest_good.is_none();
        return t.first(&copies).filter(|_| wanted);
    }
    let Some(good) = item.newest_good else {
        // Nothing to rely on: whatever nobody could judge, then the newest again.
        return t
            .first(&copies)
            .or_else(|| older(t.checked(newest), NEXT_DAY, now).then_some(newest));
    };
    // After a bad one, back through whatever nobody looked at since the good one: a newer copy
    // that opens must not age out unseen behind it.
    let bad_since = since.iter().any(|i| t.checked(*i).is_some_and(|c| !c.good));
    if bad_since && let Some(i) = t.first(since) {
        return Some(i);
    }
    let every = matches!(
        t.copy(newest).kind,
        CopyKind::ControlStore | CopyKind::Item(ItemKind::Files)
    );
    let undecided = since.iter().any(|i| t.unsure(*i).is_some());
    // While newer ones come to nothing it is what a restore would use: once a week it goes before
    // them, or their tries would take its turn for good. If it is whole again after a loss, it
    // has its turn among such copies instead, or it would always take theirs ([`crate::losses`]).
    let untried = |u: &Unsure| u.last + WEEK <= now;
    let note = notes.copies.get(&t.copy(good).name);
    let back = note.is_some_and(|n| n.lost.is_some()) && inv.fault(t.copy(good)).is_none();
    if undecided && !back && older(t.checked(good), WEEK, now) && t.unsure(good).is_none_or(untried)
    {
        return Some(good);
    }
    let due = match t.checked(newest) {
        None => every || undecided || older(t.checked(good), WEEK, now),
        Some(c) => older(Some(c), if c.good { WEEK } else { NEXT_DAY }, now),
    };
    if due {
        return Some(t.first(since).unwrap_or(newest));
    }
    if older(t.checked(good), WEEK, now) {
        return Some(good);
    }
    None
}

/// Whether the check of `item` now due reads everything there is: a mail copy's other checks read
/// some of its letters' bodies. So does its first of each four weeks, and any after a bad one,
/// or what a full check found would be good again the next day for want of looking. But once
/// one took longer than a check may, some are read until there is a verdict: a mailbox too big to
/// be read in the time there is would never get one. No other failure says anything of its size.
/// What was read is in the verdict.
pub fn full(inv: &Inventory, item: &Item, notes: &Notes, now: u64) -> bool {
    let t = Tries { inv, notes, now };
    let checked = item.copies.iter().filter_map(|i| t.checked(*i));
    let last = checked.max_by_key(|c| c.unix);
    let mut tries = item.copies.iter().filter_map(|i| t.unsure(*i));
    // A verdict of the same run came after it, and is by some already.
    if tries.any(|u| u.too_long > last.map(|c| c.unix)) {
        return false;
    }
    last.is_none_or(|c| !c.good || c.unix / MONTH != now / MONTH)
}

/// Where in `copies`, some of the item's in their order, those newer than `good` begin.
fn after(item: &Item, good: Option<u32>, copies: &[u32]) -> usize {
    let place = |i: u32| item.copies.iter().position(|o| *o == i);
    match good {
        Some(good) => copies.partition_point(|i| place(*i) <= place(good)),
        None => 0,
    }
}

/// Whether the last checks of what `item` would be restored from came to nothing, or of `next`,
/// the copy whose turn it is. Such items share a part of the day's time ([`crate::line`]).
pub fn stuck(inv: &Inventory, item: &Item, notes: &Notes, now: u64, next: u32) -> bool {
    let t = Tries { inv, notes, now };
    let copies = &item.copies[after(item, item.newest_good, &item.copies)..];
    let mut all = copies.iter().chain(&item.newest_good).chain([&next]);
    all.any(|i| t.unsure(*i).is_some())
}

fn older(c: Option<&Checked>, than: u64, now: u64) -> bool {
    c.is_none_or(|c| c.unix + than <= now)
}

/// Whether every item has been checked again, so that the notes can be relied on.
pub fn all_checked(inv: &Inventory, plan: &Plan, notes: &Notes) -> bool {
    let mut items = plan.items.values();
    items.any(|i| !i.copies.is_empty()) && plan.items.values().all(|i| settled(inv, i, notes))
}

/// Whether nothing of `item` that lost notes may have known to be good can go for want of them:
/// it has a good copy; or each is judged or given up; or those that aren't are held, and its
/// turn came and ended without a verdict. Else one database that hangs would keep everyone's
/// old copies for good.
pub fn settled(inv: &Inventory, item: &Item, notes: &Notes) -> bool {
    let t = Tries { inv, notes, now: 0 };
    let copies = || item.copies.iter().copied().filter(|i| !t.copy(*i).gone);
    let tried = copies().any(|i| t.unsure(i).is_some());
    item.newest_good.is_some()
        || copies().all(|i| {
            let held = item.held.contains(&i);
            t.copy(i).discarded || t.checked(i).is_some() || (held && tried)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{self, tests::Make};
    use jkbase_backup::ItemId;

    const NOW: u64 = rules::tests::NOW;

    /// One nobody has looked at has its turn at once; a good one again after a week, or damage
    /// to it would never be found; a bad one the next day.
    #[test]
    fn a_database_is_checked_at_once_and_then_by_what_was_found() {
        let (mut m, mut notes) = (Make::default(), Notes::lost());
        let i = m.nightly(ItemId::random(), 0, None);
        let copy = &mut m.inv.copies[i as usize];
        copy.kind = CopyKind::Item(ItemKind::Database);
        let (subject, name) = (copy.subject, copy.name.clone());
        let due = |notes: &Notes, now| {
            let items = rules::items(&m.inv, &notes.verdicts());
            next(&m.inv, &items[&subject], notes, now).is_some()
        };
        assert!(due(&notes, NOW));
        let found = |good| Checked {
            good,
            unix: NOW,
            why: None,
            newest_may_be_missing: false,
            whole_store: false,
        };
        notes.record(subject, &name, found(true));
        assert!(!due(&notes, NOW + DAY) && due(&notes, NOW + 7 * DAY));
        notes.record(subject, &name, found(false));
        assert!(!due(&notes, NOW) && due(&notes, NOW + DAY));
    }
}
