//! The control store's copies: the newest gone, and a good one left out of a listing cut short.

use super::super::tests::{Bench, DAY, bench, copied, has, report, says, verdict};
use super::*;
use crate::offsite::files_send::tests::PROJECT;
use jkbase_common::backup_status::ProblemKind::{CopyGone, CopyInDoubt, NoGoodCopy};
use jkbase_common::backup_status::{BackupStatus, ProblemKind};
use jkbase_control::store::KeeperState;

fn control(version: &str, good: bool, checked: u64) -> Verdict {
    let mut v = verdict(names::CONTROL_STORE, good, checked);
    v.copy.version_id = version.into();
    v
}

/// A whole report on these versions, all good.
fn whole(seq: u64, run: u64, good: &[&str]) -> KeeperReport {
    let mut r = report(seq, run);
    r.kept = Some(Default::default());
    r.verdicts = good.iter().map(|v| control(v, true, run)).collect();
    r
}

impl Bench {
    fn sent(&self, version: &str) {
        let c = &self.r.control;
        c.record_control_store_sent(self.now, version).unwrap();
    }

    fn missing(&self) -> bool {
        self.r.control.control_copy_missing().unwrap()
    }

    fn state(&self) -> KeeperState {
        self.r.control.keeper_state().unwrap()
    }

    async fn takes(&mut self, r: &KeeperReport) -> BackupStatus {
        self.leave(r);
        self.look(r.run_unix).await
    }
}

fn of_control(s: &BackupStatus, what: ProblemKind) -> bool {
    has(s, what, None)
}

/// Gone with an older good one left: an alert, and a new one due until it is sent. The alert stays
/// for the check that looks once a day, and ends with the next run's report.
#[tokio::test]
async fn the_newest_gone_is_an_alert_and_a_new_one_is_due_once() {
    let mut b = bench().await;
    b.sent("v2");
    b.takes(&whole(1, b.now, &["v1", "v2"])).await;
    assert!(!b.missing());
    let run = b.now + 60;
    let mut r = whole(2, run, &["v1"]);
    r.gone_copies = vec![control("v2", true, 0).copy];
    let s = b.takes(&r).await;
    assert!(of_control(&s, CopyGone) && b.missing(), "{s:?}");
    assert!(says(&s, "the control store: the newest backup is gone"));

    // Told again, it is the same finding.
    let s = b
        .takes(&KeeperReport {
            seq: 3,
            run_unix: run + 60,
            ..r
        })
        .await;
    let p = s.problems.iter().find(|p| p.what == CopyGone).unwrap();
    assert_eq!(p.since_unix, Some(run));

    // A report that only has no verdict on it takes nothing back: it stays gone, not perhaps gone.
    let s = b.takes(&whole(4, run + 80, &["v1"])).await;
    assert!(of_control(&s, CopyGone) && !of_control(&s, CopyInDoubt));

    b.sent("v3");
    assert!(!b.missing());
    assert!(of_control(&b.look(run + 90).await, CopyGone));
    let s = b.takes(&whole(5, run + 120, &["v1"])).await;
    assert!(s.alerts.is_empty() && !b.missing(), "{:?}", s.alerts);
}

/// Announced, it may be gone; the same run's second report says it is, though a new one was sent in
/// between. That is one finding: no second new copy.
#[tokio::test]
async fn both_reports_of_a_run_are_one_finding() {
    let mut b = bench().await;
    b.sent("v2");
    let mut first = whole(1, b.now, &["v1", "v2"]);
    first.deleting.copies = vec![control("v2", true, 0).copy];
    let s = b.takes(&first).await;
    assert!(of_control(&s, CopyInDoubt) && b.missing());
    b.sent("v3");
    let mut second = whole(2, b.now, &["v1"]);
    second.gone_copies = first.deleting.copies;
    let s = b.takes(&second).await;
    assert!(of_control(&s, CopyGone) && !of_control(&s, CopyInDoubt));
    assert!(!b.missing());
}

/// Deleted by somebody else, the keeper only has no verdict on it any more. Without a whole listing,
/// before it was ever checked, or with every verdict lost, that says nothing. Seen again, it is there.
#[tokio::test]
async fn the_newest_missing_from_a_whole_report_may_be_gone() {
    let mut b = bench().await;
    b.sent("v2");
    b.takes(&whole(1, b.now, &["v1"])).await;
    assert!(!b.missing(), "not checked yet");
    b.takes(&whole(2, b.now, &["v1", "v2"])).await;
    let mut cut = whole(3, b.now, &["v1"]);
    cut.kept = None;
    b.takes(&cut).await;
    assert!(!b.missing(), "the listing was cut short");
    b.takes(&whole(4, b.now, &[])).await;
    assert!(!b.missing(), "the notes were lost");
    let s = b.takes(&whole(5, b.now, &["v1"])).await;
    assert!(of_control(&s, CopyInDoubt) && b.missing());
    let s = b.takes(&whole(6, b.now + 1, &["v1", "v2"])).await;
    assert!(s.alerts.is_empty() && !b.missing(), "{:?}", s.alerts);
}

/// An older copy that goes is no news, nor is any while nobody noted which was sent last.
#[tokio::test]
async fn an_older_one_gone_is_no_alert() {
    let mut b = bench().await;
    b.sent("v2");
    let mut r = whole(1, b.now, &["v2"]);
    r.gone_copies = vec![control("v1", true, 0).copy];
    let s = b.takes(&r).await;
    assert!(s.alerts.is_empty() && !b.missing(), "{:?}", s.alerts);
    let mut state = b.state();
    newest(&mut state, &r, None);
    assert_eq!(state.control_newest, None);
}

/// After months of good copies one listing is cut short: nothing that was good is said not to be.
/// If it stays so for three days it is said; a whole report settles it at once either way.
#[tokio::test]
async fn one_cut_listing_makes_nothing_old_look_unchecked() {
    let mut b = bench().await;
    copied(&b.r.control, PROJECT, "r/a", 42);
    let start = b.now;
    b.look(start).await;
    let all = |seq, run| {
        let mut r = whole(seq, run, &["v1"]);
        r.verdicts.push(verdict("r/a", true, run));
        r
    };
    // Turned on long ago; the item's own copies are of today, so only the control store is old.
    let mut state = b.state();
    state.on_since = start - 100 * DAY;
    b.r.control.put_keeper_state(&state).unwrap();
    b.takes(&all(1, start)).await;
    for (seq, day) in [(2, 1), (3, 3)] {
        let s = b.takes(&report(seq, start + day * DAY)).await;
        assert!(!of_control(&s, NoGoodCopy), "day {day}: {:?}", s.alerts);
        assert_eq!(b.state().control_good_unix, Some(start));
    }
    let s = b.takes(&report(4, start + 4 * DAY)).await;
    assert!(of_control(&s, NoGoodCopy));
    assert!(says(&s, "is known to be good"));
    let s = b.takes(&all(5, start + 5 * DAY)).await;
    assert!(!of_control(&s, NoGoodCopy));
    b.takes(&report(6, start + 6 * DAY)).await;
    assert_eq!(b.state().control_doubt_unix, Some(start + 6 * DAY));
    let s = b.takes(&whole(7, start + 6 * DAY, &[])).await;
    assert!(of_control(&s, NoGoodCopy));
}

/// A cut listing that shows an older good one leaves the newer good; one that calls it bad, or says
/// it went, doesn't. Of a row from before the version was kept, any going counts.
#[tokio::test]
async fn only_silence_leaves_a_good_one_good() {
    let run = 1_000_000;
    let known = |version: Option<&str>| KeeperState {
        control_good_unix: Some(run - 10),
        control_good_version: version.map(Into::into),
        ..Default::default()
    };
    let after = |version, r: &KeeperReport| {
        let mut s = known(version);
        note(&mut s, r, &r.verdicts.iter().collect::<Vec<_>>(), None);
        (s.control_good_unix, s.control_bad_unix)
    };
    for version in [Some("v2"), None] {
        let mut r = report(1, run);
        assert_eq!(after(version, &r), (Some(run - 10), None));
        r.verdicts = vec![control("v1", true, run - 90)];
        assert_eq!(after(version, &r), (Some(run - 10), None));
        r.verdicts.push(control("v2", false, run));
        assert_eq!(after(version, &r), (Some(run - 90), Some(run)));
        r.verdicts.pop();
        r.gone_copies = vec![control("v2", true, 0).copy];
        assert_eq!(after(version, &r), (Some(run - 90), None));
        r.gone_copies = vec![control("v0", true, 0).copy];
        let left = if version.is_some() { 10 } else { 90 };
        assert_eq!(after(version, &r), (Some(run - left), None));
    }
}

/// What an earlier version wrote is still read, and nothing in it is an alert.
#[test]
fn an_older_row_is_read() {
    let mut row = serde_json::to_value(KeeperState::default()).unwrap();
    let fields = row.as_object_mut().unwrap();
    for new in [
        "control_good_version",
        "control_doubt_unix",
        "control_newest",
    ] {
        assert!(fields.remove(new).is_some(), "{new}");
    }
    let state: KeeperState = serde_json::from_value(row).unwrap();
    assert_eq!(state, KeeperState::default());
}
