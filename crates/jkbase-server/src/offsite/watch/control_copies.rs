//! What a report says of the control store's copies. The catalogue has no rows for them, so what is
//! known is one report's: when the newest good one was checked, and whether a newer one is bad.

use super::KeeperState;
use jkbase_backup::names;
use jkbase_backup::report::{Alert, KeeperReport, Subject, Verdict};

/// Note in `state` what `r` says; `verdicts` are its own on control-store copies, those of a time to
/// come left out.
///
/// All of it is replaced: a copy the report no longer has a verdict on has gone, or nobody knows any
/// more that it was good. But if the report has none and the listing was cut short, a bad one may
/// still be there: only the good one is forgotten.
pub(super) fn note(state: &mut KeeperState, r: &KeeperReport, verdicts: &[&Verdict]) {
    if verdicts.is_empty() && r.kept.is_none() {
        state.control_good_unix = None;
        return;
    }
    let newest = |good: bool| {
        let there = |v: &&&Verdict| {
            let went = r.gone_copies.contains(&v.copy);
            v.good == good && !went && !(good && r.deleting.copies.contains(&v.copy))
        };
        let checked = verdicts.iter().filter(there).map(|v| v.checked_unix);
        checked.max()
    };
    let (good, bad) = (newest(true), newest(false));
    state.control_good_unix = good;
    state.control_bad_unix = bad.filter(|bad| match good {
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
