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

fn on(r: &KeeperReport) -> bool {
    r.deletion == Deletion::On
}

const DATABASE: CopyKind = CopyKind::Item(ItemKind::Database);

/// It is told every day until a person gives it up, and holds up nobody else's deletions, not
/// even while the notes are rebuilt, as here. It stays in the bucket all the same.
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
            assert_eq!(on(&r), day > 0, "day {day}: {:?}", r.deletion);
        }
        assert!(!w.there(&old) && w.whole(&stuck));
        let name = at(&stuck.name.record, &stuck.name.version_id);
        w.setup.discard.insert(name);
        let tried = w.reader.seen.lock().unwrap().len();
        let r = w.quiet(2).await.report;
        assert!(on(&r) && !told(&r, &stuck));
        // Not tried again, and nothing of it deleted: it is all there is of that item.
        let seen = w.reader.seen.lock().unwrap()[tried..].to_vec();
        let kind = match control {
            true => CopyKind::ControlStore,
            false => DATABASE,
        };
        assert!(!control || seen.iter().all(|s| s.0 != kind));
        w.quiet(40).await;
        assert!(w.whole(&stuck));
    }
}

/// As after going back to a server older than one of the control store's tables, for longer than
/// copies are kept: that is told every day, by the newest copy or, on the day a week an older one
/// has its turn, the one before. None is called good or bad, and the last good one stays. Only that
/// one: those nobody could check go at their time.
#[tokio::test]
async fn control_stores_nobody_can_check_are_told_and_cost_no_good_one() {
    let mut w = World::new().await;
    let good = w.control("good").await;
    let r = w.quiet(1).await.report;
    assert_eq!(verdict(&r, &good), Some(true));
    let mut newer = Vec::new();
    for day in 0..40 {
        w.tick(DAY);
        newer.push(w.control("late").await);
        let r = w.keep().await.report;
        assert!(newer.iter().rev().take(2).any(|c| told(&r, c)), "day {day}");
        assert!(newer.iter().all(|c| verdict(&r, c).is_none()), "day {day}");
        assert_eq!(verdict(&r, &good), Some(true), "day {day}");
        assert!(w.whole(&good), "day {day}");
    }
    assert!(on(&w.report()) && !w.there(&newer[0]));
}

/// It gives way to the item's other copies the same day, and is still told while it is newer
/// than the good one.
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
    assert!(told(&r, &copies[3]));
    assert_eq!(verdict(&r, &copies[1]), Some(true));
    assert!(on(&w.quiet(1).await.report));
    let newer = w.database(db, "good 2").await;
    let r = w.quiet(8).await.report;
    assert_eq!(verdict(&r, &newer), Some(true));
    assert!(!told(&r, &copies[3]) && !told(&r, &copies[2]));
}

/// The only copy that restores had its one check on a day when none worked. A copy that hangs
/// arrives every day from then on, before the notes are rebuilt or after, and with time for
/// both of the day's checks or for only one.
#[tokio::test]
async fn new_copies_that_hang_do_not_take_an_older_ones_turn() {
    // With one byte a day, only the first in line is read, and one copy of it.
    let limits = [(3600, 1 << 30), (1000, 1 << 30), (3600, 1)];
    let cases = limits.map(|l| [(false, l), (true, l)]);
    for (rebuilt, (secs, bytes)) in cases.into_iter().flatten() {
        let what = format!("rebuilt {rebuilt}, {secs} s, {bytes} bytes");
        let mut w = World::new().await;
        (w.setup.check_secs, w.setup.check_bytes) = (secs, bytes);
        w.reader.hangs = Duration::from_secs(600);
        let other = w.database(ItemId::random(), "good 1").await;
        if rebuilt {
            w.keep().await;
        }
        w.tick(DAY);
        let Subject::Item(other_item) = other.item else {
            unreachable!()
        };
        w.database(other_item, "good 2").await;
        let db = ItemId::random();
        // Some that hang came before it, too.
        for _ in 0..3 {
            w.database(db, "late").await;
            w.tick(60);
        }
        let sound = w.database(db, "good").await;
        w.reader.down = vec![DATABASE];
        assert_eq!(verdict(&w.keep().await.report, &sound), None, "{what}");
        w.reader.down.clear();
        let mut found = None;
        for day in 1..=55 {
            w.tick(DAY);
            w.database(db, "late").await;
            let r = w.keep().await.report;
            if found.is_none() && verdict(&r, &sound) == Some(true) {
                found = Some(day);
            }
        }
        assert!(found.is_some_and(|day| day <= 20), "{what}: {found:?}");
        assert!(w.whole(&sound) && !w.there(&other), "{what}");
        // Those that hang don't pile up behind it: they go at their time.
        let left = w.sent.iter().filter(|c| c.item == sound.item && w.there(c));
        assert!(left.count() <= 33, "{what}");
    }
}

/// No check of any database works for 40 days, while copies that don't restore arrive on top of
/// the one that does. [`World::check`] sees that it stays. Every report says what is kept and
/// why, others' old copies go meanwhile, and once checks work again so do these.
#[tokio::test]
async fn a_lasting_fault_costs_no_item_its_last_good_copy() {
    let mut w = World::new().await;
    let db = ItemId::random();
    w.reader.down = vec![DATABASE];
    let sound = w.database(db, "good").await;
    let first = w.control("good").await;
    for day in 0..45 {
        let r = w.keep().await.report;
        let kept = |a: &Alert| {
            matches!(a, Alert::Keeper { message }
                if message.contains("no socket") && message.contains("kept past their 30 days"))
        };
        assert_eq!(r.alerts.iter().any(kept), day >= 30, "day {day}");
        let since = format!("the first check without a verdict was {day} days ago");
        let since = |a: &Alert| matches!(a, Alert::Keeper { message } if message.contains(&since));
        assert!(day == 0 || r.alerts.iter().any(since), "day {day}");
        assert_eq!(on(&r), day > 0, "day {day}");
        w.tick(DAY);
        w.database(db, "bad").await;
        w.control("good").await;
    }
    assert!(!w.there(&first));
    let all = |w: &World| {
        let of = w.sent.iter().filter(|c| c.item == sound.item && w.there(c));
        of.count()
    };
    assert_eq!(all(&w), 46);
    let lines = crate::run::dry_run(&w.setup, Some(&w.reader), w.now).await;
    let name = at(&sound.name.record, &sound.name.version_id);
    let keep = format!("keep {name}: it has no verdict");
    assert!(lines.unwrap().iter().any(|l| l.starts_with(&keep)));
    w.reader.down.clear();
    let r = w.quiet(1).await.report;
    assert_eq!(verdict(&r, &sound), Some(true));
    w.quiet(65).await;
    assert!(w.whole(&sound));
    assert_eq!(all(&w), 1);
}

/// Databases that hang, more than fit in a day, have a part of it between them: whatever else
/// is due is checked all the same.
#[tokio::test]
async fn copies_that_hang_leave_the_day_to_the_others() {
    let mut w = World::new().await;
    w.reader.hangs = Duration::from_secs(600);
    let hanging: Vec<ItemId> = (0..12).map(|_| ItemId::random()).collect();
    for item in &hanging {
        w.database(*item, "late").await;
    }
    // Each hangs for the first time once.
    w.quiet(3).await;
    let before = w.reader.seen.lock().unwrap().len();
    for day in 0..12 {
        w.tick(DAY);
        let control = w.control("good").await;
        let db = w.database(ItemId::random(), "good").await;
        let r = w.keep().await.report;
        assert_eq!(verdict(&r, &control), Some(true), "day {day}");
        assert_eq!(verdict(&r, &db), Some(true), "day {day}");
    }
    // They still get what is left of it.
    let seen = w.reader.seen.lock().unwrap().len() - before - 24;
    assert!(seen >= 12 * 4, "{seen}");
}

/// Copies of a kind this keeper can't check aren't held, so after lost notes nothing goes until
/// it is updated or they are given up: an older one may have been known to be good.
#[tokio::test]
async fn a_kind_it_cannot_check_holds_up_rebuilt_notes() {
    let mut w = World::new().await;
    w.reader.unknown = Some(DATABASE);
    w.control("good").await;
    let c = w.database(ItemId::random(), "good").await;
    let r = w.quiet(5).await.report;
    let Deletion::Blocked(why) = r.deletion else {
        panic!("{:?}", r.deletion);
    };
    assert!(why.iter().any(|w| w.contains("discard_records")), "{why:?}");
    let name = at(&c.name.record, &c.name.version_id);
    w.setup.discard.insert(name);
    assert!(on(&w.quiet(2).await.report));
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
