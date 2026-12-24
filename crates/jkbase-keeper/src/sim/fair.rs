//! What [`crate::line`] promises, whatever the customers' copies do.

use super::*;
use futures_util::FutureExt;
use jkbase_backup::report::Alert;
use std::panic::AssertUnwindSafe;
use tokio::time::Instant;

const HOUR: Duration = Duration::from_secs(3600);
const TEN: Duration = Duration::from_secs(600);

fn verdict(r: &KeeperReport, c: &Sent) -> Option<bool> {
    let v = r.verdicts.iter().find(|v| v.copy == c.name);
    v.map(|v| v.good)
}

fn owner(n: usize) -> Option<OwnerId> {
    Some(OwnerId::of(&format!("tenant {n}")))
}

/// For how many days the report calls `c`'s item overdue, if it does.
fn overdue(r: &KeeperReport, c: &Sent) -> Option<u64> {
    let Subject::Item(item) = c.item else {
        panic!("not an item")
    };
    let name = format!("{} (", item.to_hex());
    let mut said = r.alerts.iter().filter_map(|a| match a {
        Alert::Keeper { message } if message.starts_with("overdue for a check") => {
            let days = message.split_once(&name)?.1;
            Some(days.split_once(' ')?.0.parse().unwrap())
        }
        _ => None,
    });
    said.next()
}

/// A run, and the hours its checks took.
async fn timed(w: &mut World) -> (KeeperReport, Duration) {
    let began = Instant::now();
    let r = w.keep().await.report;
    (r, began.elapsed())
}

/// One customer adds more databases that hang than fit in a day, every day. The control store and
/// all other customers' new databases are checked the same day all along, the day is used up, and
/// each database of its own that had no turn is told.
#[tokio::test]
async fn one_customers_hanging_databases_delay_nobody() {
    let mut w = World::new().await;
    w.reader.hangs = TEN;
    w.keep().await;
    let mut hanging = Vec::new();
    for day in 0..20 {
        w.tick(DAY);
        for _ in 0..8 {
            hanging.push(w.database_of(owner(0), ItemId::random(), "late").await);
        }
        let mut others = vec![w.control("good").await];
        for n in 1..=3 {
            others.push(w.database_of(owner(n), ItemId::random(), "good").await);
        }
        let (r, took) = timed(&mut w).await;
        for c in &others {
            assert_eq!(verdict(&r, c), Some(true), "day {day}");
        }
        assert!(took >= HOUR, "day {day}: {took:?}");
        let told = hanging.iter().filter(|c| overdue(&r, c).is_some());
        let tried = |c: &&Sent| {
            let name = crate::view::at(&c.name.record, &c.name.version_id);
            r.alerts.iter().any(|a| {
                matches!(a, Alert::Keeper { message }
                    if message.starts_with(&name) && message.contains("couldn't be checked"))
            })
        };
        // Early on, while there is room to name them all.
        if day == 0 {
            // The sixth was cut short: that is no try.
            assert_eq!(told.count(), 3);
            assert_eq!(hanging.iter().filter(tried).count(), 5);
        }
    }
}

/// Databases whose checks last as long as they may, each a day: one of another customer waits
/// a turn of each of theirs, so at most twice as many days as there are such customers, however
/// many databases those have.
#[tokio::test]
async fn whole_days_of_hanging_delay_others_by_a_bounded_time() {
    for customers in [1, 3] {
        let mut w = World::new().await;
        w.reader.hangs = Duration::from_secs(100 * 3600);
        w.keep().await;
        let mut waiting: Vec<(u64, Sent)> = Vec::new();
        let mut longest = 0;
        for day in 0..24 {
            w.tick(DAY);
            for n in 0..customers {
                for _ in 0..3 {
                    w.database_of(owner(n), ItemId::random(), "late").await;
                }
            }
            let new = w.database_of(owner(9), ItemId::random(), "good").await;
            waiting.push((day, new));
            let control = w.control("good").await;
            let r = w.keep().await.report;
            assert_eq!(verdict(&r, &control), Some(true), "day {day}");
            waiting.retain(|(_, c)| verdict(&r, c).is_none());
            for (since, c) in &waiting {
                longest = longest.max(day - since + 1);
                assert_eq!(overdue(&r, c), Some(day - since), "day {day}");
            }
        }
        let bound = 2 * customers as u64 + 2;
        assert!(longest > 0 && longest <= bound, "{customers}: {longest}");
    }
}

/// Items nobody is named as the owner of, or new owners: more that hang come each day than fit in
/// one. That makes the line longer, and still it moves: nobody who came later goes first.
#[tokio::test]
async fn newcomers_join_at_the_back() {
    let mut w = World::new().await;
    w.reader.hangs = TEN;
    let mut mine: Vec<Sent> = Vec::new();
    let mut checked = 0;
    for day in 0..20 {
        for _ in 0..8 {
            w.database(ItemId::random(), "late").await;
        }
        w.tick(60);
        mine.push(w.database(ItemId::random(), "good").await);
        let control = w.control("good").await;
        let r = w.keep().await.report;
        assert_eq!(verdict(&r, &control), Some(true), "day {day}");
        let done: Vec<bool> = mine.iter().map(|c| verdict(&r, c).is_some()).collect();
        assert!(done.is_sorted_by(|a, b| a >= b), "day {day}: {done:?}");
        checked = done.iter().filter(|d| **d).count();
        w.tick(DAY);
    }
    // Three of the nine a day, at the least.
    assert!(checked >= 20 / 3, "{checked}");
}

/// A copy larger than the day's bytes, and one that takes over half its hours, beside a daily
/// control store and as many that hang as fill the day.
#[tokio::test]
async fn what_needs_most_of_a_day_gets_it() {
    for (text, bytes) in [("good", 1), ("good slow", 1 << 30)] {
        let mut w = World::new().await;
        w.reader.slow = Duration::from_secs(2000);
        w.reader.hangs = TEN;
        w.setup.check_bytes = bytes;
        let mut found = None;
        let mut sound = None;
        for day in 0..20 {
            w.control("good").await;
            for n in 0..4 {
                w.database_of(owner(n), ItemId::random(), "late").await;
            }
            // Last of all, after small ones of its own if a day has the bytes for more than one.
            if day == 3 {
                for _ in 0..if bytes > 1 { 3 } else { 0 } {
                    w.database_of(owner(9), ItemId::random(), "good").await;
                }
                w.tick(60);
                sound = Some(w.database_of(owner(9), ItemId::random(), text).await);
            }
            let r = w.keep().await.report;
            let good = sound.as_ref().and_then(|c| verdict(&r, c)) == Some(true);
            if good {
                found = Some(day);
                break;
            }
            w.tick(DAY);
        }
        // Four owners with two places each, and two days.
        assert!(found.is_some_and(|d| d <= 3 + 10), "{text}: {found:?}");
    }
}

/// Who was first in line isn't first again the next day, though it has more that needs a whole one.
#[tokio::test]
async fn the_first_in_line_goes_to_the_back() {
    let mut w = World::new().await;
    w.reader.slow = Duration::from_secs(3000);
    let mut large = Vec::new();
    for n in 0..2 {
        w.database_of(owner(n), ItemId::random(), "good").await;
        w.tick(60);
        large.push(w.database_of(owner(n), ItemId::random(), "good slow").await);
        w.tick(60);
    }
    let r = w.keep().await.report;
    assert!(large.iter().all(|c| verdict(&r, c).is_none()));
    w.tick(DAY);
    let r = w.keep().await.report;
    assert_eq!(verdict(&r, &large[0]), None);
    assert_eq!(verdict(&r, &large[1]), Some(true));
    w.tick(DAY);
    assert_eq!(verdict(&w.keep().await.report, &large[0]), Some(true));
}

/// A check that gets the keeper killed, every time: the run after it goes on with others.
#[tokio::test]
async fn a_check_that_kills_the_run_is_not_first_again() {
    let mut w = World::new().await;
    for _ in 0..5 {
        w.database_of(owner(0), ItemId::random(), "kills").await;
    }
    w.tick(60);
    let mine = w.database_of(owner(1), ItemId::random(), "good").await;
    let seen = |w: &World| w.reader.seen.lock().unwrap().len();
    assert!(AssertUnwindSafe(w.go()).catch_unwind().await.is_err());
    assert_eq!(seen(&w), 1);
    w.tick(DAY);
    assert!(AssertUnwindSafe(w.go()).catch_unwind().await.is_err());
    assert_eq!(seen(&w), 3);
    w.reader.down = vec![CopyKind::Item(ItemKind::Database)];
    w.tick(DAY);
    // Its verdict is in the notes, though both runs were killed.
    assert_eq!(verdict(&w.keep().await.report, &mine), Some(true));
}

/// The good copy under newer ones that never get a verdict is still checked every week.
#[tokio::test]
async fn the_good_copy_is_rechecked_under_undecided_ones() {
    // With time for two tries a day, and for one.
    for secs in [3600, 1000] {
        let mut w = World::new().await;
        w.setup.check_secs = secs;
        w.reader.hangs = TEN;
        let db = ItemId::random();
        let good = w.database(db, "good").await;
        let mut last = w.now;
        w.keep().await;
        for day in 0..40 {
            w.tick(DAY);
            w.database(db, "late").await;
            let r = w.keep().await.report;
            let v = r.verdicts.iter().find(|v| v.copy == good.name).unwrap();
            last = last.max(v.checked_unix);
            assert!(last + 9 * DAY > w.now, "{secs} s, day {day}");
        }
        // The newer ones had their tries all the same.
        assert!(w.reader.seen.lock().unwrap().len() >= 38);
    }
}
