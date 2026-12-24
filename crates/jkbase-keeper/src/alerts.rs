//! What a person must hear about the copies themselves (design: no new copy for two days, no
//! good one for ten, a copy found bad, copies arriving for a retired item). An item that never
//! had a copy isn't in any bucket, so the server's late-copy check covers that.

use crate::notes::Notes;
use crate::rules::Plan;
use crate::view::{DAY, Inventory, Side, at};
use jkbase_backup::report::{Alert, Subject};

const NO_NEW: u64 = 2 * DAY;
const NO_GOOD: u64 = 10 * DAY;
/// Listed in a report, which is as many as the server remembers; the rest are counted.
pub const MOST: usize = 2000;

/// Items with copies nobody could judge, in words, a line each, the first [`crate::rules::NAMED`]: every day,
/// whether or not one was tried today. Only copies that matter: newer than the one told good, if any.
pub fn unsure(inv: &Inventory, plan: &Plan, notes: &Notes, now: u64) -> Vec<String> {
    let mut out = Vec::new();
    for subject in by_standing(plan, notes) {
        let item = &plan.items[&subject];
        if item.retired.is_some() && (!notes.rebuilding || item.newest_good.is_some()) {
            continue;
        }
        let mut stuck = Vec::new();
        let mut held = 0;
        let mut oldest = None;
        for i in item.copies.iter().rev() {
            let c = &inv.copies[*i as usize];
            let unsure = notes.copies.get(&c.name).and_then(|n| n.unsure.as_ref());
            if let Some(u) = unsure.filter(|_| !c.gone && !c.discarded) {
                stuck.push((c, u));
            }
            if Some(*i) == item.told_good {
                break;
            }
            let past = c.at.uploaded + Side::Nightly.days() * DAY <= now;
            if past && item.held.contains(i) {
                held += 1;
                oldest = Some(c);
            }
        }
        let mut line = match (stuck.first(), oldest) {
            (Some((c, u)), _) => {
                let name = at(&c.name.record, &c.name.version_id);
                let mut line = format!("{name} couldn't be checked: {}", u.why);
                // By the one waiting longest: the newest may be of today, every day.
                let since = stuck.iter().map(|(_, u)| u.since).min().unwrap_or(now);
                let days = now.saturating_sub(since) / DAY;
                if days > 0 {
                    line += &format!("; the first check without a verdict was {days} days ago");
                }
                if stuck.len() > 1 {
                    line += &format!("; nor could {} older copies of the item", stuck.len() - 1);
                }
                line
            }
            (None, Some(c)) => {
                let name = at(&c.name.record, &c.name.version_id);
                format!("{name} couldn't be checked: no check has got to it yet")
            }
            (None, None) => continue,
        };
        if held > 0 {
            line += &format!(
                "; {held} of its copies are kept past their {} days, as none is known to be good",
                Side::Nightly.days()
            );
        }
        out.push(line);
    }
    crate::rules::shorten(out, "items have copies that couldn't be checked")
}

/// Named in one line of [`overdue`].
const A_LINE: usize = 25;

/// Items whose check was due and had no turn, or didn't get to its end, in words, with since when:
/// whatever verdict they have is an older one. Named as far as there is room.
pub fn overdue(plan: &Plan, notes: &Notes, now: u64) -> Vec<String> {
    let days = |since: u64| now.saturating_sub(since) / DAY;
    let mut late = by_standing(plan, notes);
    late.retain(|s| notes.waiting.contains_key(s));
    let Some(longest) = late.iter().map(|s| days(notes.waiting[s])).max() else {
        return Vec::new();
    };
    let named = late.iter().map(|s| {
        let what = match s {
            Subject::ControlStore => "the control store".into(),
            Subject::Item(i) => i.to_hex(),
        };
        format!("{what} ({} days)", days(notes.waiting[s]))
    });
    let named: Vec<String> = named.collect();
    let mut out = vec![format!(
        "items due a check that had none, as there wasn't the time: {}, the longest for {longest} \
         days. Nothing says that their newest copies are good",
        late.len()
    )];
    let lines = named.chunks(A_LINE);
    out.extend(lines.map(|l| format!("overdue for a check: {}", l.join(", "))));
    crate::rules::shorten(out, &format!("lines of up to {A_LINE} overdue items"))
}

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
