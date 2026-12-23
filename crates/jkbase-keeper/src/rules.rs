//! What is kept, how far its lock goes, and what may be deleted: pure functions of the
//! inventory, the verdicts and the time. Design: "The life of a copy", "What the keeper trusts".
//!
//! **Kept.** Every copy for its bucket's days after its upload, whatever is known about it. And,
//! of each item that isn't retired, forever ([`Keep::Always`]): its newest good copy; or, while
//! none is good, the newest, the newest not found bad, and the newest that was ever good (a
//! verdict can be wrong, and that one is the likeliest to restore).
//!
//! **Extended.** Nightly copies only, with every file they name, to the day each may go; never
//! beyond 30 days from now ([`MAX_AHEAD`]), as nobody can undo a lock.
//!
//! **Retired.** An item whose retire note is no older than its newest copy: nothing is extended
//! any more, and 30 days after the note everything goes. A copy uploaded after the note
//! overrules it. The control store has no item id, so no note can name it.
//!
//! **Deleted.** A copy past its keeping whose own lock has run out. A file only when *no copy
//! still listed names it*, kept or not: so a copy's files go only after the copy itself has
//! really gone, and a crash or a refused delete in between leaves nothing naming a missing file.

use crate::view::{CLOCK_SLACK, CopyView, DAY, FileVersion, Inventory, Side};
use jkbase_backup::report::{CopyName, Subject};
use std::collections::{BTreeMap, HashMap};

/// The furthest ahead any lock is ever set. The outside check alerts at 40 days.
pub const MAX_AHEAD: u64 = 30 * DAY;
/// Not worth a request: a lock this close to its target is left until tomorrow.
const CLOSE_ENOUGH: u64 = 3600;
/// Unreadable records named one by one: whoever can write one can write a million.
const NAMED: usize = 20;

/// What the keeper's notes say of one copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Known {
    /// The last check's answer; `None` if it never had one.
    pub good: Option<bool>,
    /// Any check ever called it good.
    pub ever_good: bool,
}

pub type Verdicts = HashMap<CopyName, Known>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Keep {
    Until(u64),
    Always,
}

/// One item, as the rules see it now.
#[derive(Debug, Clone, Default)]
pub struct Item {
    /// Its nightly copies that count (not [`CopyView::misplaced`]), oldest first.
    pub copies: Vec<u32>,
    /// When its newest copy arrived, of any kind and in either bucket: one in the wrong place
    /// shows as well that something still makes copies of the item.
    pub newest: u64,
    /// When its retire note arrived, if one holds.
    pub retired: Option<u64>,
    /// Only notes older than its newest copy: they are ignored, and a person is told.
    pub note_ignored: bool,
    pub newest_good: Option<u32>,
    /// The newest ever called good: what the item would be restored from if all else failed.
    pub fallback: Option<u32>,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub items: BTreeMap<Subject, Item>,
    /// By index into [`Inventory::copies`].
    pub keep: Vec<Option<Keep>>,
    /// Locks to extend: `(file, until)`, `(copy, until)`.
    pub extend_files: Vec<(u32, u64)>,
    pub extend_copies: Vec<(u32, u64)>,
    /// What may be deleted now, by index. Only ever acted on with no [`blocks`].
    pub due_copies: Vec<u32>,
    pub due_notes: Vec<u32>,
    pub due_unreadable: Vec<u32>,
    pub due_files: Vec<u32>,
}

fn live<'a, T>(all: &'a [T], gone: impl Fn(&T) -> bool + 'a) -> impl Iterator<Item = (u32, &'a T)> {
    let live = all.iter().enumerate().filter(move |(_, t)| !gone(t));
    live.map(|(i, t)| (i as u32, t))
}

fn copies(inv: &Inventory) -> impl Iterator<Item = (u32, &CopyView)> {
    live(&inv.copies, |c| c.gone)
}

/// The one plan for this inventory at `now`.
pub fn plan(inv: &Inventory, verdicts: &Verdicts, now: u64) -> Plan {
    let items = items(inv, verdicts);
    let keep = keep(inv, verdicts, &items);
    let mut p = Plan {
        items,
        keep,
        ..Plan::default()
    };
    extensions(inv, &mut p, now);
    due(inv, &mut p, now);
    p
}

fn items(inv: &Inventory, verdicts: &Verdicts) -> BTreeMap<Subject, Item> {
    let mut items = BTreeMap::<Subject, Item>::new();
    for (i, c) in copies(inv) {
        let item = items.entry(c.subject).or_default();
        item.newest = item.newest.max(c.at.uploaded);
        if c.side == Side::Nightly && !c.misplaced {
            item.copies.push(i);
        }
    }
    for item in items.values_mut() {
        let name = |i: &u32| &inv.copies[*i as usize].name;
        item.copies.sort_by_key(|i| {
            let c = &inv.copies[*i as usize];
            (c.at.uploaded, c.name.clone())
        });
        let known = |i: &u32| verdicts.get(name(i)).copied().unwrap_or_default();
        let last = |f: &dyn Fn(&u32) -> bool| item.copies.iter().rev().copied().find(|i| f(i));
        item.newest_good = last(&|i| known(i).good == Some(true));
        item.fallback = last(&|i| known(i).ever_good);
    }
    for (_, n) in live(&inv.notes, |n| n.gone) {
        let Some(item) = items.get_mut(&Subject::Item(n.item)) else {
            continue;
        };
        if n.at.uploaded >= item.newest {
            // The first that holds: writing more notes doesn't put the day off.
            let first = item.retired.unwrap_or(u64::MAX).min(n.at.uploaded);
            item.retired = Some(first);
        } else {
            item.note_ignored = true;
        }
    }
    for item in items.values_mut() {
        item.note_ignored &= item.retired.is_none();
    }
    items
}

/// How long each copy is kept.
fn keep(
    inv: &Inventory,
    verdicts: &Verdicts,
    items: &BTreeMap<Subject, Item>,
) -> Vec<Option<Keep>> {
    let mut keep: Vec<Option<Keep>> = vec![None; inv.copies.len()];
    for (i, c) in copies(inv) {
        keep[i as usize] = Some(Keep::Until(c.at.uploaded + c.side.days() * DAY));
    }
    for (subject, item) in items.iter() {
        let bad = |i: &u32| {
            let known = verdicts.get(&inv.copies[*i as usize].name);
            known.is_some_and(|k| k.good == Some(false))
        };
        let special = match item.newest_good {
            Some(g) => vec![g],
            None => {
                let not_bad = item.copies.iter().rev().find(|i| !bad(i));
                let newest = item.copies.last();
                [newest, not_bad, item.fallback.as_ref()]
                    .into_iter()
                    .flatten()
                    .copied()
                    .collect()
            }
        };
        for i in special {
            let slot = &mut keep[i as usize];
            let kept = match item.retired {
                None => Keep::Always,
                Some(t) => Keep::Until(t + Side::Nightly.days() * DAY),
            };
            *slot = (*slot).max(Some(kept));
        }
        // A copy that overrules a note stays until the note is gone, or the note would hold
        // again and retire a live item. The newest is enough.
        if item.note_ignored {
            let of_item = copies(inv).filter(|(_, c)| c.subject == *subject);
            if let Some((i, _)) = of_item.max_by_key(|(_, c)| c.at.uploaded) {
                keep[i as usize] = Some(Keep::Always);
            }
        }
    }
    keep
}

/// Raise every kept nightly copy's lock, and those of the files it names, to the day it may go.
fn extensions(inv: &Inventory, p: &mut Plan, now: u64) {
    let mut files = vec![0u64; inv.files.len()];
    for item in p.items.values().filter(|i| i.retired.is_none()) {
        for &i in &item.copies {
            let c = &inv.copies[i as usize];
            let until = match p.keep[i as usize] {
                Some(Keep::Always) => now + MAX_AHEAD,
                Some(Keep::Until(t)) => t.min(now + MAX_AHEAD),
                None => continue,
            };
            if until <= now {
                continue;
            }
            if short(c.at.lock, until) {
                p.extend_copies.push((i, until));
            }
            for f in inv.named_by(c) {
                files[f as usize] = files[f as usize].max(until);
            }
        }
    }
    let wanted = files.into_iter().enumerate().filter(|(_, t)| *t > 0);
    p.extend_files = wanted
        .filter(|(f, t)| short(inv.files[*f].at.lock, *t))
        .map(|(f, t)| (f as u32, t))
        .collect();
    // Soonest to run out first, should the run be cut short.
    p.extend_files
        .sort_by_key(|(f, _)| inv.files[*f as usize].at.lock.until);
}

fn short(lock: crate::view::Lock, until: u64) -> bool {
    !lock.compliance || lock.until + CLOSE_ENOUGH < until
}

fn due(inv: &Inventory, p: &mut Plan, now: u64) {
    for (i, c) in copies(inv) {
        let past = matches!(p.keep[i as usize], Some(Keep::Until(t)) if t <= now);
        if past && c.at.lock.until <= now {
            p.due_copies.push(i);
        }
    }
    // A note that holds goes last of all: without it, a copy left over would be a live item's.
    // One that is overruled goes as soon as it can.
    for (i, n) in live(&inv.notes, |n| n.gone) {
        let item = p.items.get(&Subject::Item(n.item));
        let done = item.is_none_or(|item| n.at.uploaded < item.newest);
        let aged = n.at.uploaded + Side::Nightly.days() * DAY <= now;
        if done && aged && n.at.lock.until <= now {
            p.due_notes.push(i);
        }
    }
    for (i, u) in live(&inv.unreadable, |u| u.gone) {
        let aged = u.at.uploaded + Side::Nightly.days() * DAY <= now;
        if u.discarded && aged && u.at.lock.until <= now {
            p.due_unreadable.push(i);
        }
    }
    let mut named = vec![false; inv.files.len()];
    for (_, c) in copies(inv) {
        for f in inv.named_by(c) {
            named[f as usize] = true;
        }
    }
    let old =
        |f: &FileVersion| f.at.lock.until <= now && f.at.uploaded + f.side.days() * DAY <= now;
    p.due_files = live(&inv.files, |f| f.gone)
        .filter(|(i, f)| !named[*i as usize] && old(f))
        .map(|(i, _)| i)
        .collect();
}

/// Why nothing may be deleted on this inventory, however sure the plan looks. Empty means it
/// may. (The switch, lost notes and the clock are the run's to add.)
pub fn blocks(inv: &Inventory, verdicts: &Verdicts, now: u64) -> Vec<String> {
    let mut why = inv.gaps.clone();
    // A damaged record, or one of a kind or format newer than this program, could name any file.
    let unknown: Vec<_> = live(&inv.unreadable, |u| u.gone)
        .filter(|(_, u)| !u.discarded)
        .collect();
    if unknown.len() > NAMED {
        why.push(format!("{} records can't be opened", unknown.len()));
    }
    for (_, u) in unknown.into_iter().take(NAMED) {
        why.push(format!(
            "{} can't be opened ({}), so what it names is unknown",
            crate::view::at(&u.key, &u.at.version),
            u.why
        ));
    }
    if inv.copies.iter().all(|c| c.gone) {
        why.push("no copies at all were found".into());
    }
    for (_, c) in copies(inv) {
        // Nobody knows what an unreadable part list names. Once a check has found its copy bad
        // that no longer matters; until then the fault may have been in this one download.
        let bad = |l: &u32| inv.lists[*l as usize].bad.is_some();
        let known_bad = verdicts.get(&c.name).is_some_and(|k| k.good == Some(false));
        if !known_bad && c.lists.iter().any(bad) {
            why.push(format!(
                "{} names a part list that can't be read, and hasn't been checked",
                crate::view::at(&c.name.record, &c.name.version_id)
            ));
            continue;
        }
        // Once good, files and all, and now not whole: something is deleting, or the listing
        // isn't the bucket's.
        if verdicts.get(&c.name).is_some_and(|k| k.ever_good)
            && let Some(fault) = inv.fault(c)
        {
            let name = crate::view::at(&c.name.record, &c.name.version_id);
            why.push(format!("{name} was good before, and now {fault}"));
        }
    }
    let ahead = |t: u64| t > now + CLOCK_SLACK;
    let files = inv.files.iter().filter(|f| ahead(f.at.uploaded)).count();
    let copies = inv.copies.iter().filter(|c| ahead(c.at.uploaded)).count();
    if files + copies > 0 {
        why.push(format!(
            "{} uploads are dated in the future",
            files + copies
        ));
    }
    why
}

#[cfg(test)]
#[path = "rules_tests.rs"]
mod tests;
