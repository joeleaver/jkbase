//! Copies whose check never ends in a verdict: they hang, or need more memory than there is.

use super::*;
use crate::view::at;
use jkbase_backup::report::{Alert, Deletion};

fn told(r: &KeeperReport, c: &Sent) -> bool {
    let name = at(&c.name.record, &c.name.version_id);
    r.alerts.iter().any(|a| {
        matches!(a, Alert::Keeper { message }
            if message.contains(&name) && message.contains("couldn't be checked"))
    })
}

fn verdict(r: &KeeperReport, c: &Sent) -> Option<bool> {
    let v = r.verdicts.iter().find(|v| v.copy == c.name);
    v.map(|v| v.good)
}

/// While the notes are rebuilt it holds up deletion, and every report says which it is. Only a
/// person can let go of it; it stays in the bucket all the same.
#[tokio::test]
async fn a_copy_nobody_can_check_is_told_daily_until_given_up() {
    for control in [false, true] {
        let mut w = World::new().await;
        let db = ItemId::random();
        let old = w.database(db, "good 1").await;
        w.tick(DAY);
        w.database(db, "good 2").await;
        let stuck = match control {
            true => w.control("late").await,
            false => w.database(ItemId::random(), "late").await,
        };
        for day in 0..40 {
            let r = w.quiet(1).await.report;
            assert!(told(&r, &stuck), "day {day}");
            assert_eq!(verdict(&r, &stuck), None);
            let Deletion::Blocked(why) = &r.deletion else {
                panic!("day {day}: {:?}", r.deletion);
            };
            let hint = why.iter().any(|w| w.contains("discard_records"));
            // From the day after the first try.
            assert!(hint || day == 0, "{why:?}");
        }
        assert!(w.there(&old));
        let name = at(&stuck.name.record, &stuck.name.version_id);
        w.setup.discard.insert(name);
        let tried = w.reader.seen.lock().unwrap().len();
        let r = w.quiet(2).await.report;
        assert_eq!(r.deletion, Deletion::On);
        assert!(!told(&r, &stuck) && !w.there(&old));
        // Not tried again, and nothing of it deleted: it is all there is of that item.
        let seen = w.reader.seen.lock().unwrap()[tried..].to_vec();
        let kind = match control {
            true => CopyKind::ControlStore,
            false => CopyKind::Item(ItemKind::Database),
        };
        assert!(!control || seen.iter().all(|s| s.0 != kind));
        w.quiet(40).await;
        assert!(w.whole(&stuck));
    }
}

/// It gives way to the item's other copies, and is still told while it is newer than the good one.
#[tokio::test]
async fn an_older_copy_gets_its_turn() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let mut copies = Vec::new();
    for text in ["bad", "good 1", "late 1", "late 2"] {
        copies.push(w.database(db, text).await);
        w.tick(60);
    }
    let r = w.keep().await.report;
    assert!(told(&r, &copies[3]) && verdict(&r, &copies[1]).is_none());
    let r = w.quiet(1).await.report;
    assert!(told(&r, &copies[2]) && told(&r, &copies[3]));
    let r = w.quiet(1).await.report;
    assert_eq!(verdict(&r, &copies[1]), Some(true));
    assert!(told(&r, &copies[3]));
    // The good one ends the wait for all before it, and the rebuilding.
    assert_eq!(w.quiet(1).await.report.deletion, Deletion::On);
    let newer = w.database(db, "good 2").await;
    let r = w.quiet(8).await.report;
    assert_eq!(verdict(&r, &newer), Some(true));
    assert!(!told(&r, &copies[3]) && !told(&r, &copies[2]));
}

/// A restore finds the parts of a project's files by the lists alone, so refuses the copy.
#[tokio::test]
async fn a_files_record_with_a_loose_part_is_bad() {
    let mut w = World::new().await;
    let part = w.file("part", FileRole::Part).await;
    let main = w.file("good", FileRole::Main).await;
    let item = ItemId::random();
    let r = CopyRecord::new_files(item, 1, CopySchedule::Nightly, w.now, vec![main, part]);
    let sent = w.record(&r, &[], false).await;
    let r = w.quiet(1).await.report;
    let v = r.verdicts.iter().find(|v| v.copy == sent.name).unwrap();
    assert!(!v.good && v.why.as_ref().unwrap().contains("loose part"));
}
