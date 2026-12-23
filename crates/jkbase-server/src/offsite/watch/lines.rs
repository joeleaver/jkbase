//! What a person is told. The lines go to another company's log (`GET /backup/watch`), so they are
//! our own fixed words with counts and times in them, never the keeper's text: it may quote names,
//! a provider's error, or what a hostile server wrote. That is in the log here ([`Line::outside`])
//! and in the operator's status, with the projects.
//!
//! **No owner hides another:** things are counted by kind of trouble, with how many owners have it
//! and how long the latest has, so one more shows whoever's many are already there; and the list
//! the operator gets is shared out by owner ([`shared`]).

use super::items::{NOBODY, Owned, PLATFORM, over};
use super::{EMAIL_TOLD_SECS, SILENT_AFTER_SECS, UNSETTLED_AFTER_SECS};
use jkbase_backup::report::Alert;
use jkbase_common::backup::printable;
use jkbase_common::backup_status::{Problem, ProblemKind};
use jkbase_control::store::{KeeperState, is_to_come};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// One thing to say; `key` is what stays the same of it from day to day.
pub(super) struct Line {
    pub(super) key: String,
    pub(super) text: String,
    /// For whoever asks from outside too; if not, for the log alone.
    pub(super) outside: bool,
}

pub(super) fn line(key: impl Into<String>, text: impl Into<String>) -> Line {
    Line {
        key: key.into(),
        text: text.into(),
        outside: true,
    }
}

/// The outside check is set up and what it asks about isn't: it must not hear that all is well.
pub(super) fn no_reports() -> Line {
    line(
        "no reports",
        "nobody checks the backups: the server's backup config has watch_token_sha256 but no \
         keeper_report_key, so it reads no reports from the keeper",
    )
}

/// The keeper's own words.
fn logged(key: String, words: String) -> Line {
    Line {
        outside: false,
        ..line(key, format!("the keeper says: {words}"))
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
        unsettled(state, now, &mut out);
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
                    "the keeper told of a large deletion {} ago; `jkbase backup-status` has its email",
                    ago(Some(*received), now)
                ),
            ));
            let words = format!("{}: {}", email.subject, email.body);
            out.push(logged(format!("email {run_unix}"), printable(&words)));
        }
    }
    let (ours, others): (Vec<_>, Vec<_>) = problems.iter().partition(|(o, _)| o == PLATFORM);
    let (unknown, theirs): (Vec<_>, Vec<_>) = others.into_iter().partition(|(o, _)| o == NOBODY);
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
    if !unknown.is_empty() {
        let n = unknown.len();
        out.push(line(
            "not in the catalogue",
            format!(
                "the keeper has alerts about {n} things that aren't in the server's catalogue, as after \
                 an older control store was restored; `jkbase backup-status` lists them, and \
                 docs/keeper.md, \"Not in the catalogue\", says what to do"
            ),
        ));
    }
    if let Some(last) = &state.last {
        let messages = last.alerts.iter().filter_map(|a| match a {
            Alert::Keeper { message } => Some(message),
            _ => None,
        });
        let mut n = last.alerts_left_out;
        for m in messages {
            n += 1;
            out.push(logged(format!("keeper {m}"), printable(m)));
        }
        if n > 0 {
            out.push(line(
                "keeper",
                format!(
                    "the keeper reports {n} things to look at; `jkbase backup-status` has them"
                ),
            ));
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

/// Whether the last word on some deletion is still that it was about to be made.
fn unsettled(state: &KeeperState, now: u64, out: &mut Vec<Line>) {
    let last = state.last.as_ref().filter(|r| !r.deleting.is_none());
    if let Some(r) = last.filter(|r| over(r.run_unix, UNSETTLED_AFTER_SECS, now)) {
        out.push(line(
            "unsettled",
            format!(
                "the keeper said {} ago what it was going to delete, and never what became of it",
                ago(Some(r.run_unix), now)
            ),
        ));
    }
}

fn said(what: ProblemKind) -> &'static str {
    match what {
        ProblemKind::NeverCopied => "never backed up, though due",
        ProblemKind::NoNewCopy => "no new backup for two days or more",
        ProblemKind::NoGoodCopy => "no backup of the last ten days is known to be good",
        ProblemKind::BadCopy => "the backup checked last is bad",
        ProblemKind::CopyGone => "the newest backup is gone from the provider",
        ProblemKind::CopyInDoubt => "the newest backup may be gone from the provider, all or part",
        ProblemKind::CopiedAfterDelete => "deleted here, but backups still arrive",
        ProblemKind::NotInCatalogue => "not in the server's catalogue",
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
