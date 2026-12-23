//! What a person is told. The lines leave the server (`GET /backup/watch`), so they hold counts
//! and times: the operator's status has the projects.
//!
//! **No owner hides another:** things are counted by kind of trouble, with how many owners have it
//! and how long the latest has, so one more shows whoever's many are already there; and the list
//! the operator gets is shared out by owner ([`shared`]).

use super::items::{Owned, PLATFORM, over};
use super::{EMAIL_TOLD_SECS, SILENT_AFTER_SECS};
use jkbase_backup::report::Alert;
use jkbase_common::backup::printable;
use jkbase_common::backup_status::{Problem, ProblemKind};
use jkbase_control::store::{KeeperState, is_to_come};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// The keeper's own messages passed on, and how much of each.
const MOST_MESSAGES: usize = 20;
const MESSAGE_CHARS: usize = 300;

/// One thing to say; `key` is what stays the same of it from day to day.
pub(super) struct Line {
    pub(super) key: String,
    pub(super) text: String,
}

fn line(key: impl Into<String>, text: impl Into<String>) -> Line {
    Line {
        key: key.into(),
        text: text.into(),
    }
}

fn ago(since: Option<u64>, now: u64) -> String {
    match since {
        Some(t) if !is_to_come(t, now) => match now.saturating_sub(t) / 3600 {
            h @ 0..48 => format!("{h} hours"),
            h => format!("{} days", h / 24),
        },
        _ => "nobody knows how long".into(),
    }
}

fn cut(text: &str) -> String {
    printable(&text.chars().take(MESSAGE_CHARS).collect::<String>())
}

/// Everything to say at `now`, what concerns all first.
pub(super) fn lines(
    state: &KeeperState,
    refused: &[String],
    problems: &[Owned],
    now: u64,
) -> Vec<Line> {
    let mut out = Vec::new();
    if state.key.is_some() {
        silence(state, now, &mut out);
    }
    if !refused.is_empty() {
        let n = refused.len();
        out.push(line(
            "refused",
            format!("the keeper's reports can't all be used ({n} at fault); `jkbase backup-status` says why"),
        ));
    }
    for (received, run_unix, email) in &state.emails {
        if now.abs_diff(*received) < EMAIL_TOLD_SECS {
            out.push(line(
                format!("deletion {run_unix}"),
                format!(
                    "a large deletion is coming: {}; `jkbase backup-status` has the keeper's whole email",
                    cut(&email.subject)
                ),
            ));
        }
    }
    let (ours, theirs): (Vec<_>, Vec<_>) = problems.iter().partition(|(o, _)| o == PLATFORM);
    for (_, p) in ours {
        out.push(line(
            format!("control {:?}", p.what),
            format!(
                "the control store: {} ({})",
                said(p.what),
                ago(p.since_unix, now)
            ),
        ));
    }
    if let Some(last) = &state.last {
        let messages = last.alerts.iter().filter_map(|a| match a {
            Alert::Keeper { message } => Some(message),
            _ => None,
        });
        let messages: Vec<_> = messages.collect();
        for m in messages.iter().take(MOST_MESSAGES) {
            out.push(line(
                format!("keeper {m}"),
                format!("the keeper says: {}", cut(m)),
            ));
        }
        let more = messages.len().saturating_sub(MOST_MESSAGES) as u64 + last.alerts_left_out;
        if more > 0 {
            out.push(line("more", format!("the keeper says {more} more things")));
        }
    }
    let mut kinds: BTreeMap<ProblemKind, Vec<&Owned>> = BTreeMap::new();
    for p in theirs {
        kinds.entry(p.1.what).or_default().push(p);
    }
    for (what, all) in kinds {
        let owners: BTreeSet<_> = all.iter().map(|(o, _)| o).collect();
        let times = || all.iter().map(|(_, p)| p.since_unix);
        // `None`, of which nobody knows, is the longest.
        let (longest, latest) = (times().min().flatten(), times().max().flatten());
        out.push(line(
            format!("{what:?}"),
            format!(
                "{} things of {} owners: {} (the longest: {}; the latest: {})",
                all.len(),
                owners.len(),
                said(what),
                ago(longest, now),
                ago(latest, now)
            ),
        ));
    }
    out
}

/// Whether there has been no valid report for too long, counted from the last one's run or from
/// when reports were turned on.
fn silence(state: &KeeperState, now: u64, out: &mut Vec<Line>) {
    let run = state.last.as_ref().map(|r| r.run_unix);
    let known = [Some(state.on_since), run].into_iter().flatten();
    let since = known.filter(|t| !is_to_come(*t, now)).max();
    if since.is_none_or(|t| over(t, SILENT_AFTER_SECS, now)) {
        let ever = if run.is_some() {
            ""
        } else {
            ", nor ever before"
        };
        out.push(line(
            "silent",
            format!(
                "no valid report from the keeper for {}{ever}",
                ago(since, now)
            ),
        ));
    }
}

fn said(what: ProblemKind) -> &'static str {
    match what {
        ProblemKind::NeverCopied => "never backed up, though due",
        ProblemKind::NoNewCopy => "no new backup for two days or more",
        ProblemKind::NoGoodCopy => "no backup of the last ten days was found good",
        ProblemKind::BadCopy => "the backup checked last is bad",
        ProblemKind::CopiedAfterDelete => "deleted here, but backups still arrive",
        ProblemKind::Unreadable => "the server can't tell how its backups stand",
        ProblemKind::Unknown => "something is wrong",
    }
}

/// At most `most` of `problems`, one of each owner in turn, and how many are left out.
pub(super) fn shared(problems: Vec<Owned>, most: usize) -> (Vec<Problem>, u64) {
    let total = problems.len();
    let mut owners: BTreeMap<String, VecDeque<Problem>> = BTreeMap::new();
    for (owner, p) in problems {
        owners.entry(owner).or_default().push_back(p);
    }
    // Who has fewest goes first: with more owners than places, many accounts of one person's
    // still come after whoever has a single thing wrong only by their names.
    let mut queue: Vec<_> = owners.into_values().collect();
    queue.sort_by_key(VecDeque::len);
    let mut out = Vec::new();
    while out.len() < most.min(total) {
        out.extend(queue.iter_mut().filter_map(VecDeque::pop_front));
    }
    out.truncate(most);
    let left = (total - out.len()) as u64;
    (out, left)
}
