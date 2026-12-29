//! What the reports say of the control store's copies. The catalogue has no rows for them, so what is
//! known is in [`KeeperState`]: when the newest good one was checked, whether a newer one is bad, and
//! whether the one sent last is still there.

use super::KeeperState;
use jkbase_backup::names;
use jkbase_backup::report::{Alert, CopyName, KeeperReport, Subject, Verdict};
use jkbase_control::store::{Absence, CopyAbsent, NewestControl, still_good};

/// Note in `state` what `r` says; `verdicts` are its own on control-store copies, those of a time to
/// come left out, and `sent` the version of the copy sent last.
///
/// A whole report replaces all of it: a copy it has no verdict on has gone, or nobody knows any more
/// that it was good. One that couldn't see everything takes nothing back by leaving a copy out: a
/// bad one stays bad, and a good one good for as long as [`still_good`] says.
pub(super) fn note(
    state: &mut KeeperState,
    r: &KeeperReport,
    verdicts: &[&Verdict],
    sent: Option<String>,
) {
    newest(state, r, sent);
    let whole = r.kept.is_some();
    let went = |c: &CopyName| r.gone_copies.contains(c);
    let there = verdicts.iter().filter(|v| !went(&v.copy));
    let (good, bad): (Vec<&Verdict>, Vec<_>) = there.partition(|v| v.good);
    let good = { good.into_iter() }
        .filter(|v| !r.deleting.copies.contains(&v.copy))
        .max_by_key(|v| v.checked_unix);
    let since = state.control_doubt_unix.unwrap_or(r.run_unix);
    let stays = !whole
        && state.control_good_unix > good.map(|v| v.checked_unix)
        && !spoken_against(state.control_good_version.as_deref(), r, &bad)
        && still_good(since, r.run_unix);
    if stays {
        state.control_doubt_unix = Some(since);
    } else {
        state.control_doubt_unix = None;
        state.control_good_unix = good.map(|v| v.checked_unix);
        state.control_good_version = good.map(|v| v.copy.version_id.clone());
    }
    let before = state.control_bad_unix.filter(|_| !whole);
    let bad = bad.iter().map(|v| v.checked_unix).max().max(before);
    state.control_bad_unix = bad.filter(|bad| match state.control_good_unix {
        Some(good) if good > *bad => false,
        // Checked in one run, either may be the newer copy. Only the keeper knows, and says so if it
        // is the bad one; or that it couldn't look at everything.
        Some(good) if good == *bad => r.alerts.iter().any(|a| match a {
            Alert::BadCopy { subject, copy } => {
                *subject == Subject::ControlStore || copy.record == names::CONTROL_STORE
            }
            Alert::Keeper { .. } => true,
            _ => false,
        }),
        _ => true,
    });
}

/// Whether `r` says that `version` is gone, may be, or is `bad`; of one nobody noted, whether it says
/// so of any.
fn spoken_against(version: Option<&str>, r: &KeeperReport, bad: &[&Verdict]) -> bool {
    let bad = bad.iter().map(|v| &v.copy);
    let mut all = r.gone_copies.iter().chain(&r.deleting.copies).chain(bad);
    all.any(|c| {
        c.record == names::CONTROL_STORE && version.is_none_or(|version| c.version_id == version)
    })
}

/// Note whether the copy sent last is there. The keeper tells only what it deleted itself, so one a
/// report had a verdict on counts as perhaps gone too once a whole report has none, and still has a
/// good older one: had the keeper lost its notes, that one's would be missing as well.
fn newest(state: &mut KeeperState, r: &KeeperReport, sent: Option<String>) {
    let run = r.run_unix;
    // The second report of a run still speaks of the copy the first did, though the one sent in its
    // place may be there by now.
    let known = state.control_newest.take().filter(|n| {
        sent.as_ref() == Some(&n.version_id) || n.absent.is_some_and(|a| a.said_unix == run)
    });
    let before = known.as_ref().and_then(|n| n.absent);
    let was_seen = known.is_some();
    let Some(version_id) = known.map(|n| n.version_id).or(sent) else {
        return;
    };
    let name = CopyName {
        record: names::CONTROL_STORE.into(),
        version_id,
    };
    let say = |why| {
        Some(CopyAbsent {
            why,
            since_unix: before.map_or(run, |a| a.since_unix),
            said_unix: run,
        })
    };
    let older_good = |v: &Verdict| v.good && v.copy.record == names::CONTROL_STORE;
    let seen = r.verdicts.iter().any(|v| v.copy == name);
    let absent = if r.gone_copies.contains(&name) {
        say(Absence::Gone)
    } else if r.deleting.copies.contains(&name) {
        say(Absence::MayBeGone)
    } else if seen {
        None
    } else if before.is_none() && was_seen && r.kept.is_some() && r.verdicts.iter().any(older_good)
    {
        say(Absence::MayBeGone)
    } else {
        before
    };
    state.control_newest = (was_seen || seen || absent.is_some()).then_some(NewestControl {
        version_id: name.version_id,
        absent,
    });
}

#[cfg(test)]
#[path = "control_copies_tests.rs"]
mod tests;
