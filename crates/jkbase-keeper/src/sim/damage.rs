//! Objects that are damaged, or that no server of ours would write, and a machine that can't
//! write: deletion stops for as long as it must, a person is told, and it has an end.

use super::*;
use crate::fake_s3::Fault;
use crate::view::{at, plain};
use axum::http::Method;
use jkbase_backup::report::{Alert, Deletion};

fn told(o: &Outcome, name: &str) -> bool {
    let about = |a: &Alert| matches!(a, Alert::Keeper { message } if message.contains(name));
    o.report.alerts.iter().any(about)
}

fn on(o: &Outcome) -> bool {
    o.report.deletion == Deletion::On
}

/// How a part list is made unreadable.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Harm {
    /// Its bytes changed after it was sent.
    Flipped,
    /// It was never there.
    Absent,
    /// Sent as it is, and no part list.
    Junk,
}

/// One bad part list, in either bucket, of a copy nobody will ever check. A damaged one holds
/// deletion up for a week, one not understood until a person gives the copy up; either way a
/// person hears daily, and no good copy loses anything.
#[tokio::test]
async fn a_bad_part_list_does_not_stop_deletion_for_ever() {
    for hourly in [true, false] {
        for harm in [Harm::Flipped, Harm::Absent, Harm::Junk] {
            let what = format!("{harm:?}, hourly {hourly}");
            let mut w = World::new().await;
            let (db, item) = (ItemId::random(), ItemId::random());
            let old = w.database(db, "good 1").await;
            let part = w.file("part", FileRole::Part).await;
            let list = w.list(std::slice::from_ref(&part)).await;
            w.files(item, 1, list.clone(), std::slice::from_ref(&part))
                .await;
            w.setup.deletion = false;
            w.keep().await;
            w.tick(DAY);
            w.database(db, "good 2").await;
            w.quiet(32).await;
            w.setup.deletion = true;

            let src = w.dir.path().join("src");
            std::fs::write(&src, "not a list").unwrap();
            let to = if hourly { &w.hourly } else { &w.nightly };
            let mut bad = match harm {
                Harm::Junk => {
                    let role = FileRole::PartList;
                    let sent = to.send_file(&w.key, &src, Encoding::Zstd, role);
                    sent.await.unwrap()
                }
                _ => to.send_part_list(&w.key, vec![part.clone()]).await.unwrap(),
            };
            match harm {
                Harm::Flipped => {
                    let mut s = w.provider.lock();
                    let key = names::object(&bad.id);
                    let o = s.objects.iter_mut().find(|o| o.key == key).unwrap();
                    *o.body.last_mut().unwrap() ^= 1;
                }
                Harm::Absent => bad.version_id = "v999999".into(),
                Harm::Junk => {}
            }
            let main = to.send_file(&w.key, &src, Encoding::Zstd, FileRole::Main);
            let main = main.await.unwrap();
            let schedule = match hourly {
                true => CopySchedule::Hourly,
                false => CopySchedule::Nightly,
            };
            let r = CopyRecord::new_files(item, 2, schedule, w.now, vec![main, bad]);
            let (record, put) = to.send_record(&r).await.unwrap();
            // A newer nightly copy the same day: the keeper checks that one.
            w.tick(3600);
            let good = w.files(item, 3, list, std::slice::from_ref(&part)).await;

            for day in 0..7 {
                w.tick(if day == 0 { 60 } else { DAY });
                let done = w.keep().await;
                assert!(!on(&done) && told(&done, &record), "{what}, day {day}");
            }
            assert!(w.provider.lock().deleted.is_empty(), "{what}");
            assert!(w.there(&old), "{what}");
            let done = w.quiet(1).await;
            if harm == Harm::Junk {
                assert!(!on(&done), "{what}");
                let done = w.quiet(35).await;
                assert!(!on(&done) && told(&done, &record), "{what}");
                assert!(w.there(&old), "{what}");
                w.setup.discard.insert(at(&record, &put.version_id));
                assert!(on(&w.quiet(1).await), "{what}");
            } else {
                assert!(on(&done), "{what}: {:?}", done.report.deletion);
                // The hourly one is past its time already, and may be gone.
                assert!(hourly || told(&done, &record), "{what}");
            }
            assert!(!w.there(&old) && w.whole(&good), "{what}");
            // The bad copy goes in its time, like any.
            let done = w.quiet(35).await;
            assert!(on(&done) && !told(&done, &record), "{what}");
            assert!(!w.provider.lock().has(&record, &put.version_id), "{what}");
        }
    }
}

/// A world with a part list that can be made unreadable and readable again.
async fn with_a_list() -> (World, String, Sent) {
    let mut w = World::new().await;
    // Never called good, or the second time would be a loss.
    w.reader.unknown = Some(CopyKind::Item(ItemKind::Files));
    // The first run ends the wait for every item to be checked.
    let other = w.database(ItemId::random(), "good").await;
    w.keep().await;
    let item = ItemId::random();
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    let key = names::object(&list.id);
    w.files(item, 1, list, std::slice::from_ref(&part)).await;
    (w, key, other)
}

fn flip(w: &World, key: &str) {
    let mut s = w.provider.lock();
    let o = s.objects.iter_mut().find(|o| o.key == key).unwrap();
    *o.body.last_mut().unwrap() ^= 1;
}

/// Refuse every download of `key`, or every look at its lock.
fn refuse(w: &World, key: &str, lock: bool) {
    let key = key.to_string();
    w.provider.lock().faults = Some(Box::new(move |_, m, p, q| {
        let hit = m == Method::GET && p.ends_with(&key) && q.contains("retention") == lock;
        hit.then_some(Fault::Refuse)
    }));
}

/// A look at which the list couldn't be fetched doesn't start the week anew, and one that could
/// read it does.
#[tokio::test]
async fn the_week_counts_damaged_looks_only() {
    let (mut w, key, _) = with_a_list().await;
    flip(&w, &key);
    w.quiet(3).await;
    refuse(&w, &key, false);
    assert!(!on(&w.quiet(1).await));
    w.provider.lock().faults = None;
    assert!(!on(&w.quiet(3).await));
    assert!(on(&w.quiet(1).await));
    flip(&w, &key);
    assert!(on(&w.quiet(1).await));
    flip(&w, &key);
    assert!(!on(&w.quiet(7).await));
    assert!(on(&w.quiet(1).await));
}

/// Two damaged looks a week apart are no week of them: not if nobody looked in between, and not
/// if the list was read in between, on a day when something else was wrong.
#[tokio::test]
async fn two_looks_are_no_week() {
    for off in [true, false] {
        let (mut w, key, other) = with_a_list().await;
        flip(&w, &key);
        assert!(!on(&w.quiet(1).await));
        if off {
            w.tick(8 * DAY);
        } else {
            flip(&w, &key);
            refuse(&w, &other.files[0].0, true);
            assert!(!on(&w.quiet(6).await));
            w.provider.lock().faults = None;
            flip(&w, &key);
            w.tick(DAY);
        }
        let done = w.keep().await;
        assert!(!on(&done) && told(&done, "damaged part list"), "off {off}");
        assert_eq!(on(&w.quiet(3).await), off);
    }
}

/// What the provider won't serve stops deletion until a person gives the copy up; and that
/// deletes nothing sooner.
#[tokio::test]
async fn a_list_or_record_never_served_ends_when_a_person_gives_it_up() {
    for record in [true, false] {
        let (mut w, list, _) = with_a_list().await;
        let copy = w.sent.last().unwrap().clone();
        let key = if record { &copy.name.record } else { &list };
        refuse(&w, key, false);
        let done = w.quiet(10).await;
        assert!(!on(&done) && told(&done, &copy.name.record), "{record}");
        w.setup
            .discard
            .insert(at(&copy.name.record, &copy.name.version_id));
        let done = w.quiet(1).await;
        assert!(on(&done), "{record}: {:?}", done.report.deletion);
        assert!(w.there(&copy));
        w.provider.lock().faults = None;
        w.quiet(1).await;
        assert!(w.whole(&copy));
    }
}

/// A copy once good loses a file: only a person can say that this is all right, and when they
/// have, deletion goes on.
#[tokio::test]
async fn a_loss_ends_when_a_person_gives_the_copy_up() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let old = w.database(db, "good 1").await;
    w.keep().await;
    w.tick(DAY);
    w.database(db, "good 2").await;
    let hurt = w.database(ItemId::random(), "good").await;
    w.keep().await;
    let lost = hurt.files[0].0.clone();
    w.provider.lock().objects.retain(|o| o.key != lost);
    w.sent.retain(|c| c.name != hurt.name);
    let done = w.quiet(40).await;
    assert!(!on(&done) && told(&done, &hurt.name.record));
    assert!(w.provider.lock().deleted.is_empty());
    let name = at(&hurt.name.record, &hurt.name.version_id);
    w.setup.discard.insert(name);
    w.quiet(1).await;
    assert!(!w.there(&old));
    // Its item has no better one, so it stays: given up is not thrown away.
    assert!(w.there(&hurt));
}

/// Names no request or report can hold. A report still goes out and names each; nothing is
/// deleted; and given up as the report shows them, they are in nobody's way.
#[tokio::test]
async fn odd_names_stop_deletion_and_not_the_report() {
    let long = format!("r/{}", "x".repeat(300));
    for key in [
        "r/", "r/..", "r/./a", "r/a b", "r/\u{e9}", "t/", "t/..", &long,
    ] {
        let mut w = World::new().await;
        let db = ItemId::random();
        let old = w.database(db, "good 1").await;
        w.keep().await;
        w.tick(DAY);
        w.database(db, "good 2").await;
        let body = {
            let s = w.provider.lock();
            let o = s.get(&old.name.record, &old.name.version_id).unwrap();
            o.body.clone()
        };
        let version = w.provider.lock().put("nightly", key, body, false);
        let name = plain(&at(key, &version));
        let done = w.quiet(40).await;
        assert!(!on(&done) && told(&done, &name), "{key:?}");
        assert_eq!(w.report().run_unix, done.report.run_unix, "{key:?}");
        assert!(w.provider.lock().deleted.is_empty(), "{key:?}");
        assert!(done.report.listed.is_some(), "{key:?}");
        w.setup.discard.insert(name);
        let done = w.quiet(1).await;
        assert!(on(&done), "{key:?}: {:?}", done.report.deletion);
        assert!(!w.there(&old), "{key:?}");
    }
}

/// What goes must be told: no report, no deletion.
#[tokio::test]
async fn nothing_goes_if_no_report_can_be_written() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let old = w.database(db, "good 1").await;
    w.keep().await;
    w.tick(DAY);
    w.database(db, "good 2").await;
    w.setup.deletion = false;
    w.quiet(35).await;
    w.setup.deletion = true;
    w.tick(DAY);
    // In the way of any report of this run.
    let blocks = (0..2).map(|n| w.setup.report_dir.join(format!("{:020}.new", w.now + n)));
    for b in blocks.clone() {
        std::fs::create_dir(b).unwrap();
    }
    assert!(w.go().await.is_err());
    assert!(w.there(&old) && w.provider.lock().deleted.is_empty());
    for b in blocks {
        std::fs::remove_dir(b).unwrap();
    }
    assert!(on(&w.quiet(1).await));
    assert!(!w.there(&old));
}

/// No scratch space: locks are still extended, and nothing is judged or deleted.
#[tokio::test]
async fn without_scratch_space_locks_go_on() {
    let mut w = World::new().await;
    let c = w.database(ItemId::random(), "good").await;
    w.keep().await;
    let scratch = w.setup.state_dir.join("work");
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::write(&scratch, "in the way").unwrap();
    let done = w.quiet(35).await;
    assert!(!on(&done) && told(&done, "scratch"), "{:?}", done.problems);
    assert!(w.whole(&c));
    let s = w.provider.lock();
    let o = s.get(&c.files[0].0, &c.files[0].1).unwrap();
    assert!(o.until > w.now + 28 * DAY);
}

/// A provider that sends the keeper elsewhere has done nothing: no lock counts as set, and no
/// copy as gone.
#[tokio::test]
async fn a_redirect_is_no_success() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let old = w.database(db, "good 1").await;
    w.keep().await;
    w.tick(DAY);
    w.database(db, "good 2").await;
    w.setup.deletion = false;
    w.quiet(40).await;
    w.setup.deletion = true;
    w.provider.lock().faults = Some(Box::new(|_, m, p, _| {
        let ours = m == Method::DELETE || m == Method::PUT;
        (ours && p.starts_with("/nightly/")).then_some(Fault::Redirect)
    }));
    let done = w.quiet(1).await;
    assert!(done.report.gone_copies.is_empty() && done.deleted_files == 0);
    assert_eq!(done.extended, 0);
    assert!(told(&done, "deletions were refused"), "{:?}", done.problems);
    assert!(w.whole(&old));
}
