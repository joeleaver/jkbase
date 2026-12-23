//! A run that deletes: the report before, the one after, and what is left if it was cut off.

use super::tests::{Bench, DAY, bench, copied, report, says, verdict};
use super::*;
use crate::offsite::files_send::tests::PROJECT;
use jkbase_backup::report::{CopyName, Email};
use jkbase_control::store::Absence;

const HOUR: u64 = 60 * 60;

fn name(record: &str) -> CopyName {
    verdict(record, true, 0).copy
}

fn email(body: &str) -> Option<Email> {
    Some(Email {
        subject: "large".into(),
        body: body.into(),
    })
}

/// The two reports of one run that deletes `r/a`, numbered `seq` and the next.
fn pair(seq: u64, run: u64) -> (KeeperReport, KeeperReport) {
    let mut first = report(seq, run);
    first.large_deletion = email("many");
    let mut second = first.clone();
    second.seq += 1;
    first.deleting.copies = vec![name("r/a")];
    second.gone_copies = vec![name("r/a")];
    second.alerts = vec![Alert::Keeper {
        message: "1 deletions were refused".into(),
    }];
    (first, second)
}

fn absent(b: &Bench, item: &ItemId) -> Option<Absence> {
    let copies = b.r.control.list_backup_copies(item).unwrap();
    copies[0].absent.map(|a| a.why)
}

/// Both are seen, together or one after the other: one email, and the second's news.
#[tokio::test]
async fn both_reports_of_a_run_make_one_email() {
    for apart in [false, true] {
        let mut b = bench().await;
        let item = copied(&b.r.control, PROJECT, "r/a", 42);
        let (first, second) = pair(5, b.now);
        b.leave(&first);
        if apart {
            let s = b.look(b.now).await;
            assert_eq!(s.large_deletions.len(), 1);
            assert!(says(&s, "a large deletion") && !says(&s, "the keeper reports"));
            assert_eq!(s.last_report.unwrap().deleting.copies, 1);
            assert_eq!(absent(&b, &item), Some(Absence::MayBeGone));
            std::fs::remove_file(b.path(5)).unwrap();
        }
        b.leave(&second);
        let s = b.look(b.now + HOUR).await;
        assert_eq!((b.last(), s.large_deletions.len()), (Some(6), 1));
        assert!(says(&s, "a large deletion") && says(&s, "the keeper reports 1 things"));
        assert!(s.refused.is_empty());
        let seen = s.last_report.unwrap();
        assert_eq!((seen.gone.copies, seen.deleting.is_none()), (1, true));
        assert_eq!(absent(&b, &item), Some(Absence::Gone));
    }
}

/// The same words of another run are another email, and so are other words of the same run.
#[tokio::test]
async fn emails_that_differ_are_all_told() {
    let mut b = bench().await;
    for (seq, run, body) in [(1, 0, "many"), (2, 1, "many"), (3, 1, "more")] {
        let mut r = report(seq, b.now + run);
        r.large_deletion = email(body);
        b.leave(&r);
    }
    assert_eq!(b.look(b.now + 1).await.large_deletions.len(), 3);
}

/// The first goes between the listing and the reading: the second is taken in the same look, and
/// nothing is called refused.
#[tokio::test]
async fn a_report_replaced_while_it_is_read_is_no_fault() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    let (first, second) = pair(5, b.now);
    b.leave(&second);
    let (from, away) = (b.path(6), b.dir.path().join("second"));
    std::fs::rename(&from, &away).unwrap();
    b.leave(&first);
    let old = b.path(5);
    b.watch.outbox.before_read = Some(Box::new(move |seq| {
        if seq == 5 {
            std::fs::rename(&away, &from).unwrap();
            std::fs::remove_file(&old).unwrap();
        }
    }));
    let s = b.look(b.now).await;
    assert_eq!((b.last(), s.large_deletions.len()), (Some(6), 1));
    assert!(s.refused.is_empty(), "{:?}", s.refused);
    assert_eq!(absent(&b, &item), Some(Absence::Gone));
}

/// The keeper never takes its last report away: if somebody does, that is said.
#[tokio::test]
async fn a_report_that_goes_with_none_after_it_is_said() {
    let mut b = bench().await;
    b.leave(&report(5, b.now));
    let old = b.path(5);
    b.watch.outbox.before_read = Some(Box::new(move |_| std::fs::remove_file(&old).unwrap()));
    let s = b.look(b.now).await;
    assert_eq!((b.last(), s.refused.len()), (None, 1));
    assert!(says(&s, "1 at fault"));
}

/// Killed after the first: what it named may be gone, its email is told, and if nothing more comes
/// that is an alert before the silence is. The next run says what became of it.
#[tokio::test]
async fn a_run_cut_off_leaves_doubt_until_the_next() {
    let mut b = bench().await;
    let gone = copied(&b.r.control, PROJECT, "r/a", 42);
    let (mut first, _) = pair(5, b.now);
    b.r.add_project("other", "t-other");
    let kept = copied(&b.r.control, "other", "r/b", 7);
    first.deleting.copies.push(name("r/b"));
    b.leave(&first);
    let never = "never what became of it";
    let s = b.look(b.now).await;
    assert!(says(&s, "a large deletion") && !says(&s, never));
    for item in [&gone, &kept] {
        assert_eq!(absent(&b, item), Some(Absence::MayBeGone));
    }
    assert!(!says(&b.look(b.now + 36 * HOUR - 1).await, never));
    assert!(says(&b.look(b.now + 36 * HOUR).await, never));

    let run = b.now + 2 * DAY;
    let mut next = report(9, run);
    next.gone_copies = vec![name("r/a")];
    next.verdicts = vec![verdict("r/b", true, run)];
    b.leave(&next);
    assert!(!says(&b.look(run).await, never));
    assert_eq!(absent(&b, &gone), Some(Absence::Gone));
    assert_eq!(absent(&b, &kept), None);
    assert!(b.verdict_of(&kept).unwrap().good);
}

/// A good verdict on a copy that is being deleted, or called bad in the same report, confirms
/// nothing: local files are freed by it.
#[tokio::test]
async fn a_copy_in_doubt_confirms_nothing() {
    let mut b = bench().await;
    copied(&b.r.control, PROJECT, "r/a", 42);
    let mut r = report(1, b.now);
    r.verdicts = vec![verdict("r/a", true, b.now)];
    r.deleting.copies = vec![name("r/a")];
    b.leave(&r);
    b.look(b.now).await;
    assert_eq!((b.last(), b.confirmed()), (Some(1), None));
    let mut r = report(2, b.now);
    r.verdicts = vec![verdict("r/a", true, b.now), verdict("r/a", false, b.now)];
    b.leave(&r);
    b.look(b.now).await;
    assert_eq!((b.last(), b.confirmed()), (Some(2), None));
    b.leave(&{
        let mut r = report(3, b.now);
        r.verdicts = vec![verdict("r/a", true, b.now)];
        r
    });
    b.look(b.now).await;
    assert_eq!(b.confirmed(), Some(42));
}

/// A deletion that isn't settled is carried on from run to run, its email with it, dated anew each
/// day: told once, however long that takes. Another email in between is told, and so is the same one
/// of a later deletion.
#[tokio::test]
async fn an_unfinished_deletion_is_told_once() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    let body = |day: u64| {
        format!(
            "On 2026-01-{day:02} much was due: 3 of 9. Not before 2026-02-{day:02}; some today."
        )
    };
    let start = b.now;
    for day in 0..6 {
        let now = start + day * DAY;
        let mut r = report(day + 1, now);
        r.large_deletion = email(&body(day + 1));
        r.deleting.copies = vec![name("r/a")];
        b.leave(&r);
        let s = b.look(now).await;
        assert_eq!(s.large_deletions.len(), usize::from(day < 3), "{day}");
        assert_eq!(says(&s, "a large deletion"), day < 3);
        assert!(!says(&s, "never what became of it"));
        assert_eq!(absent(&b, &item), Some(Absence::MayBeGone));
    }
    let now = start + 6 * DAY;
    let mut r = report(7, now);
    r.large_deletion = email("On 2026-01-07 much was due: 4 of 9.");
    b.leave(&r);
    assert_eq!(b.look(now).await.large_deletions.len(), 1);
    let now = now + DAY;
    let mut r = report(8, now);
    r.large_deletion = email(&body(8));
    b.leave(&r);
    assert_eq!(b.look(now).await.large_deletions.len(), 2);
}

/// Bad by the listing alone, then the file is back: bad until it is checked again, then good.
#[tokio::test]
async fn a_copy_called_bad_by_the_listing_is_good_after_its_next_check() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    let start = b.now;
    // Each run's day, its verdict, and the day of the check behind it.
    let runs = [(0, true, 0), (1, false, 1), (2, true, 0), (3, true, 3)];
    for (seq, (day, good, checked)) in (1..).zip(runs) {
        let now = start + day * DAY;
        let mut r = report(seq, now);
        r.verdicts = vec![verdict("r/a", good, start + checked * DAY)];
        b.leave(&r);
        b.look(now).await;
        assert_eq!(
            b.verdict_of(&item).unwrap().good,
            day == 0 || day == 3,
            "{day}"
        );
    }
}

/// A whole report without a verdict on it: then nobody knows, and what was good isn't. The next that
/// has one says so again, from the same check.
#[tokio::test]
async fn a_copy_without_a_verdict_is_no_longer_good() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    let checked = b.now;
    for (seq, has) in [(1, true), (2, false), (3, true)] {
        let mut r = report(seq, b.now + seq);
        r.kept = Some(Default::default());
        r.verdicts
            .extend(has.then(|| verdict("r/a", true, checked)));
        b.leave(&r);
        b.look(b.now + seq).await;
        assert_eq!(b.verdict_of(&item).map(|v| v.good), has.then_some(true));
    }
    let mut r = report(4, b.now + 4);
    r.verdicts = vec![verdict("r/a", false, b.now + 4)];
    b.leave(&r);
    b.leave(&report(5, b.now + 5));
    b.look(b.now + 5).await;
    assert!(!b.verdict_of(&item).unwrap().good, "a bad one stays bad");
}

/// Two deletions of files alone name no item, and differ only in how much goes. Both are told, though
/// the first isn't finished or the keeper couldn't save its notes.
#[tokio::test]
async fn another_deletion_of_files_alone_is_told_too() {
    let mail = |day: u64, mib: &str| {
        email(&format!(
            "On 2026-01-{day:02} the backup keeper found much more than usual newly due to be deleted:\n\n\
             - 0 of 20 items, and {mib} MiB of 100.0 MiB\n- that is over 10% of the bytes\n"
        ))
    };
    let unsaved = Deletion::Blocked(vec!["the keeper's notes couldn't be saved: x".into()]);
    for (unfinished, end) in [(true, Deletion::On), (false, unsaved)] {
        let mut b = bench().await;
        let mut r = report(1, b.now);
        r.large_deletion = mail(1, "30.0");
        r.deletion = end;
        if unfinished {
            r.deleting.others = vec!["r/x@v1".into()];
        }
        b.leave(&r);
        assert_eq!(b.look(b.now).await.large_deletions.len(), 1);
        let now = b.now + DAY;
        let mut r = report(2, now);
        r.large_deletion = mail(2, "35.0");
        b.leave(&r);
        assert_eq!(b.look(now).await.large_deletions.len(), 2, "{unfinished}");
    }
}
