//! What is kept, how far its lock goes, and what may be deleted: pure functions of the
//! inventory, the verdicts and the time. Design: "The life of a copy", "What the keeper trusts".
//!
//! **Kept.** Every copy for its bucket's days after its upload, whatever is known about it. And,
//! of each item that isn't retired, forever ([`Keep::Always`]): its newest good copy; or, while
//! none is good, the newest, the newest not found bad, the newest that was ever good (a
//! verdict can be wrong, and that one is the likeliest to restore), and every one that has had no
//! verdict ([`Item::held`]): any of them may be the only one that restores. A later good copy
//! lets them all go; so does a person, one by one, in `discard_records`. Not held are copies of
//! a kind this keeper can't check, or each new kind would pile up until the next update.
//! A good copy seen without a file since its check ([`crate::losses`]) is told bad, and may be:
//! until a new check says, it is kept, and so is what would be if it were not there.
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
//!
//! **Not sure what a copy names, no deletion** ([`blocks`]). That must end, or one damaged
//! object would stop deletion for good. A copy naming a *damaged* part list is waited for
//! [`UNREAD_WAIT`]: no program could restore it, so nothing a good copy needs hangs on it. All
//! else waits for a person, who can give the copy up by name (`discard_records`).

use crate::view::{CLOCK_SLACK, CopyView, DAY, FileVersion, Inventory, ListState, Side, at};
use jkbase_backup::report::{CopyName, Subject};
use std::collections::{BTreeMap, HashMap};

/// The furthest ahead any lock is ever set. The outside check alerts at 40 days.
pub const MAX_AHEAD: u64 = 30 * DAY;
/// Not worth a request: a lock this close to its target is left until tomorrow.
const CLOSE_ENOUGH: u64 = 3600;
/// How long a part list must have been found damaged, by every run that could read it, before
/// deletion goes on without it: time for a person to hear and look, should the fault be this
/// machine's.
pub const UNREAD_WAIT: u64 = 7 * DAY;
/// And how many times: a keeper that was off for a week has not looked for a week.
pub const UNREAD_LOOKS: u32 = 5;
/// Two looks sooner after one another are one: a little under a day, as runs start unevenly.
pub const LOOKS_APART: u64 = DAY - DAY / 4;
/// Of each reason, named one by one: whoever can write one bad record can write a million.
pub const NAMED: usize = 20;

/// What the keeper's notes say of one copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Known {
    /// The last check's answer; `None` if it never had one.
    pub good: Option<bool>,
    /// Any check ever called it good.
    pub ever_good: bool,
    /// Its last check came to nothing.
    pub unsure: bool,
    /// Seen without a file it needs since its check, and so told bad.
    pub lost: bool,
    /// If a part list it names was found damaged, every time it could be read since the first.
    pub unread: Option<Looks>,
}

/// Separate looks at a damaged part list, all alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Looks {
    pub since: u64,
    pub last: u64,
    pub times: u32,
}

impl Looks {
    pub fn first(now: u64) -> Self {
        Self {
            since: now,
            last: now,
            times: 1,
        }
    }

    pub fn again(&mut self, now: u64) {
        if self.last + LOOKS_APART <= now {
            self.last = now;
            self.times += 1;
        }
    }

    /// Days yet to wait, at the least.
    fn left(&self, now: u64) -> u64 {
        let time = (self.since + UNREAD_WAIT).saturating_sub(now).div_ceil(DAY);
        time.max(UNREAD_LOOKS.saturating_sub(self.times).into())
    }
}

pub type Verdicts = HashMap<CopyName, Known>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Keep {
    Until(u64),
    /// For want of a verdict ([`Item::held`]), until one of the item is told good.
    Held,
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
    /// A note is older than its newest copy, and so is ignored: whether or not a later one holds.
    pub note_ignored: bool,
    pub newest_good: Option<u32>,
    /// The newest that is told good: it has lost nothing since its check.
    pub told_good: Option<u32>,
    /// The newest ever called good: what the item would be restored from if all else failed.
    pub fallback: Option<u32>,
    /// While none is told good: every copy without a verdict that may yet get one, oldest first.
    pub held: Vec<u32>,
    /// A check of one of its copies came to nothing. Until then the held ones only await their
    /// turn, and their locks aren't extended: after lost notes that would be every copy there
    /// is, kept a month longer for nothing.
    pub tried: bool,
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

/// Every item with a copy listed.
pub fn items(inv: &Inventory, verdicts: &Verdicts) -> BTreeMap<Subject, Item> {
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
        item.told_good = last(&|i| known(i).good == Some(true) && !known(i).lost);
        item.fallback = last(&|i| known(i).ever_good);
        if item.told_good.is_none() {
            let open = |i: &u32| {
                let c = &inv.copies[*i as usize];
                known(i).good.is_none() && !c.discarded && !c.uncheckable
            };
            item.tried = item.copies.iter().any(|i| known(i).unsure);
            item.held = item.copies.iter().copied().filter(open).collect();
        }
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
        let good = |i: &u32| {
            let known = verdicts.get(&inv.copies[*i as usize].name);
            known.and_then(|k| k.good)
        };
        let newest = item.copies.iter().rev().copied();
        // Back to the one told good; the good ones before it have lost something.
        let since = newest.clone().take_while(|i| Some(*i) != item.told_good);
        let mut special: Vec<u32> = since.filter(|i| good(i) == Some(true)).collect();
        special.extend(item.told_good);
        if item.told_good.is_none() {
            let not_bad = newest.clone().find(|i| good(i) != Some(false));
            special.extend(newest.clone().next());
            special.extend(not_bad.into_iter().chain(item.fallback));
        }
        let special = special.into_iter().map(|i| (i, Keep::Always));
        let held = item.held.iter().map(|i| (*i, Keep::Held));
        for (i, kept) in special.chain(held) {
            let slot = &mut keep[i as usize];
            let kept = match item.retired {
                None => kept,
                Some(t) => Keep::Until(t + Side::Nightly.days() * DAY),
            };
            *slot = (*slot).max(Some(kept));
        }
        // A copy that overrules a note stays until the note is gone, or the note would hold
        // again: and retire a live item, or cut short the 30 days a later note began. The newest
        // is enough.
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
                Some(Keep::Held) if item.tried => now + MAX_AHEAD,
                Some(Keep::Held) => (c.at.uploaded + c.side.days() * DAY).min(now + MAX_AHEAD),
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
        if u.discarded && !u.unfetched && aged && u.at.lock.until <= now {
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
/// may. (The switch, lost notes and the clock are the run's to add.) `now` is the time now, not
/// the run's start: a copy that arrived since isn't from the future.
pub fn blocks(inv: &Inventory, verdicts: &Verdicts, now: u64) -> Vec<String> {
    // First what a person must not miss, then what anyone can write by the million; each cut
    // short, so that none crowds out another.
    let mut lost = Vec::new();
    let mut why = shorten(inv.gaps.clone(), "things couldn't be read");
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
            at(&u.key, &u.at.version),
            u.why
        ));
    }
    if inv.copies.iter().all(|c| c.gone) {
        why.push("no copies at all were found".into());
    }
    for (_, c) in copies(inv).filter(|(_, c)| !c.discarded) {
        // Once good, files and all, and now not whole: something is deleting, or the listing
        // isn't the bucket's.
        if verdicts.get(&c.name).is_some_and(|k| k.ever_good)
            && let Some(fault) = inv.fault(c)
        {
            let name = at(&c.name.record, &c.name.version_id);
            lost.push(format!("{name} was good before, and now {fault}"));
        }
    }
    why.splice(0..0, shorten(lost, "copies once good have a fault"));
    why.extend(unread(inv, verdicts, now).waiting);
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

/// Copies naming a part list that can't be read, in words, the first [`NAMED`] by name.
#[derive(Debug, Default)]
pub struct Unread {
    /// What they name is unknown, so nothing may be deleted.
    pub waiting: Vec<String>,
    /// Waited for long enough ([`UNREAD_WAIT`]): they go in their time, like any copy.
    pub given_up: Vec<String>,
}

pub fn unread(inv: &Inventory, verdicts: &Verdicts, now: u64) -> Unread {
    let mut out = Unread::default();
    for (_, c) in copies(inv).filter(|(_, c)| !c.discarded) {
        // One that was good and now has a fault is never given up without a person ([`blocks`]).
        if verdicts.get(&c.name).is_some_and(|k| k.ever_good) && inv.fault(c).is_some() {
            continue;
        }
        let lists = || c.lists.iter().map(|l| &inv.lists[*l as usize].state);
        let name = at(&c.name.record, &c.name.version_id);
        if lists().any(|s| *s == ListState::Unlisted) {
            out.waiting.push(format!(
                "{name} names a part list that is there and wasn't listed: the listing isn't whole"
            ));
            continue;
        }
        let unfetched = lists().find_map(|s| match s {
            ListState::Unfetched(why) => Some(why),
            _ => None,
        });
        if let Some(why) = unfetched {
            out.waiting.push(format!(
                "{name} names a part list that couldn't be fetched ({why}): if that lasts, the \
                 copy can be given up in discard_records"
            ));
            continue;
        }
        let unknown = lists().find_map(|s| match s {
            ListState::Unknown(why) => Some(why),
            _ => None,
        });
        if let Some(why) = unknown {
            out.waiting.push(format!(
                "{name} names a part list this keeper doesn't understand ({why}): update the \
                 keeper, or give the copy up in discard_records"
            ));
            continue;
        }
        let damaged = lists().find_map(|s| match s {
            ListState::Damaged(why) => Some(why),
            _ => None,
        });
        let Some(why) = damaged else { continue };
        let looks = verdicts.get(&c.name).and_then(|k| k.unread);
        let left = looks.unwrap_or(Looks::first(now)).left(now);
        if left == 0 {
            out.given_up.push(format!(
                "{name} names a damaged part list ({why}): deletion no longer waits for it"
            ));
        } else {
            out.waiting.push(format!(
                "{name} names a damaged part list ({why}): deletion waits {left} more days for \
                 it, or until the copy is given up in discard_records"
            ));
        }
    }
    for all in [&mut out.waiting, &mut out.given_up] {
        let what = "copies name part lists that can't be read";
        *all = shorten(std::mem::take(all), what);
    }
    out
}

/// The first [`NAMED`], and how many more `what` there are.
pub fn shorten(mut all: Vec<String>, what: &str) -> Vec<String> {
    if all.len() > NAMED {
        let more = all.len() - NAMED;
        all.truncate(NAMED);
        all.push(format!("{more} more {what}"));
    }
    all
}

#[cfg(test)]
#[path = "rules_tests.rs"]
pub(crate) mod tests;
