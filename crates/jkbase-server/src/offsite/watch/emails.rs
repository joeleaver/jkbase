//! The keeper's emails about large deletions: each deletion is told once, however often it comes.
//!
//! Both reports of a run carry the run's email. A later run carries it again if the deletion isn't
//! finished, or if the keeper couldn't save its notes: it then counts anew from the same last count,
//! and finds the same again every day, dated anew and grown by what little changed. **What isn't
//! surely the same is told**: twice is a nuisance, never is a loss.

use super::KeeperState;
use jkbase_backup::report::{Alert, Deletion, Email, KeeperReport};

/// The keeper's words, in every last report of a run that couldn't save its notes.
const UNSAVED: &str = "the keeper's notes couldn't be saved";
/// Above the items an email names.
const NAMED: &str = "Items that were retired:";

/// Remember `r`'s email if it is new, before `r` becomes the last report. Returns whether its notes
/// are unsaved ([`jkbase_control::store::TakenReport::notes_unsaved`]).
pub(super) fn note(state: &mut KeeperState, r: &KeeperReport, now: u64) -> bool {
    // The first report of a run can't say yet whether its notes were saved, so what counts is how
    // the run before ended.
    if let Some(last) = state.last.as_ref().filter(|l| l.run_unix != r.run_unix) {
        state.found_again = last.notes_unsaved;
    }
    let unfinished = state.last.as_ref().is_some_and(|l| !l.deleting.is_none());
    let again = unfinished || state.found_again;
    if let Some(email) = &r.large_deletion {
        let told = |(_, run, e): &(u64, u64, Email)| {
            (*run == r.run_unix && e == email)
                || (again && (same_but_dates(e, email) || same_count(e, email)))
        };
        if !state.emails.iter().any(told) {
            state.emails.push((now, r.run_unix, email.clone()));
        }
    }
    // Without a whole listing nothing was counted, so the old count stands though notes were saved.
    says_unsaved(r) || (state.found_again && r.kept.is_none())
}

/// Whether an email remembered may come once more, and must stay remembered.
pub(super) fn may_come_again(state: &KeeperState) -> bool {
    let last = state.last.as_ref();
    state.found_again || last.is_some_and(|l| l.notes_unsaved || !l.deleting.is_none())
}

fn says_unsaved(r: &KeeperReport) -> bool {
    let blocked: &[String] = match &r.deletion {
        Deletion::Blocked(why) => why,
        _ => &[],
    };
    // With deletion off it is only among the alerts.
    let own = r.alerts.iter().filter_map(|a| match a {
        Alert::Keeper { message } => Some(message),
        _ => None,
    });
    blocked.iter().chain(own).any(|w| w.contains(UNSAVED))
}

/// Whether two emails say the same: the keeper writes the day into each.
fn same_but_dates(a: &Email, b: &Email) -> bool {
    fn words(text: &str) -> impl Iterator<Item = &str> {
        let date = |w: &str| {
            let w = w.trim_end_matches(|c: char| c.is_ascii_punctuation());
            let shape = |(i, c): (usize, u8)| match i {
                4 | 7 => c == b'-',
                _ => c.is_ascii_digit(),
            };
            w.len() == 10 && w.bytes().enumerate().all(shape)
        };
        text.split_whitespace().filter(move |w| !date(w))
    }
    a.subject == b.subject && words(&a.body).eq(words(&b.body))
}

/// Whether `new` counts what `told` did: from the same last count, the same items, and not so many
/// more bytes that these alone would be a large deletion (over 10%).
fn same_count(told: &Email, new: &Email) -> bool {
    let (Some(a), Some(b)) = (Counted::of(told), Counted::of(new)) else {
        return false;
    };
    (a.items, a.of_items, a.of_mib, &a.named) == (b.items, b.of_items, b.of_mib, &b.named)
        && b.mib <= a.mib + a.of_mib / 10.0
}

/// What an email says is due, of what the last count had.
struct Counted<'a> {
    items: u64,
    of_items: u64,
    mib: f64,
    of_mib: f64,
    named: Vec<&'a str>,
}

impl<'a> Counted<'a> {
    /// `None` if it is worded otherwise: then it is told.
    fn of(e: &'a Email) -> Option<Self> {
        let mut lines = e.body.lines();
        let (items, of_items, mib, of_mib) = lines.find_map(|l| {
            let words: Vec<_> = l.split_whitespace().collect();
            let ["-", n, "of", all, "items,", "and", x, "MiB", "of", y, "MiB"] = words[..] else {
                return None;
            };
            Some((
                n.parse().ok()?,
                all.parse().ok()?,
                x.parse().ok()?,
                y.parse().ok()?,
            ))
        })?;
        Some(Self {
            items,
            of_items,
            mib,
            of_mib,
            named: lines.skip_while(|l| *l != NAMED).collect(),
        })
    }
}

#[cfg(test)]
#[path = "emails_tests.rs"]
mod tests;
