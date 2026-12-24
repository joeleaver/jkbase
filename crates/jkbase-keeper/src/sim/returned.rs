//! Copies that lost a file and are whole again ([`crate::losses`]), in the line for the day's
//! checks ([`crate::line`]) and beside copies without a verdict ([`crate::due`]).

use super::*;
use crate::fake_s3::Object;
use crate::losses;
use crate::notes::Store;
use futures_util::FutureExt;
use jkbase_backup::report::{Alert, Deletion};
use std::panic::AssertUnwindSafe;

const TEN: Duration = Duration::from_secs(600);

fn verdict(r: &KeeperReport, c: &Sent) -> Option<bool> {
    let v = r.verdicts.iter().find(|v| v.copy == c.name);
    v.map(|v| v.good)
}

fn owner(n: usize) -> Option<OwnerId> {
    Some(OwnerId::of(&format!("tenant {n}")))
}

/// `copies` lose their main files for one run, which tells them bad. Then it is the next day.
async fn lose_and_return(w: &mut World, copies: &[Sent]) {
    let lost: Vec<Object> = {
        let mut s = w.provider.lock();
        let take = |c: &Sent| {
            let at = s.objects.iter().position(|o| o.key == c.files[0].0);
            s.objects.remove(at.unwrap())
        };
        copies.iter().map(take).collect()
    };
    let r = w.go().await.unwrap().report;
    assert!(copies.iter().all(|c| verdict(&r, c) == Some(false)));
    w.provider.lock().objects.extend(lost);
    w.tick(DAY);
}

/// A copy of a project's files, `text` its index and nothing else.
async fn index(w: &mut World, item: ItemId, text: &str) -> Sent {
    let main = w.file(text, FileRole::Main).await;
    let r = CopyRecord::new_files(item, 1, CopySchedule::Nightly, w.now, vec![main]);
    w.record(&r, &[], true).await
}

/// Older copies of a dozen databases, each another customer's, are whole again and their checks
/// hang, more than fit in a day. Once each did, nobody waits for them, and another's copy that is
/// whole again and sound was good by then.
#[tokio::test]
async fn whole_again_and_hanging_they_delay_nobody() {
    let mut w = World::new().await;
    w.reader.hangs = TEN;
    let mut hanging = Vec::new();
    for _ in 0..12 {
        hanging.push(w.database(ItemId::random(), "good moody").await);
    }
    let sound = w.database_of(owner(1), ItemId::random(), "good").await;
    w.keep().await;
    w.tick(DAY);
    for c in &hanging {
        let Subject::Item(item) = c.item else {
            unreachable!()
        };
        w.database(item, "good").await;
    }
    w.quiet(8).await;
    w.tick(DAY);
    lose_and_return(
        &mut w,
        &[&hanging[..], std::slice::from_ref(&sound)].concat(),
    )
    .await;
    w.reader.moody = Some("good moody");
    w.keep().await;
    w.quiet(2).await;
    w.tick(DAY);
    for day in 0..12 {
        let new = [
            w.control("good").await,
            w.database_of(owner(2), ItemId::random(), "good").await,
        ];
        let before = w.reader.seen.lock().unwrap().len();
        let r = w.keep().await.report;
        for c in new.iter().chain([&sound]) {
            assert_eq!(verdict(&r, c), Some(true), "day {day}");
        }
        // The rest of the day is theirs.
        let seen = w.reader.seen.lock().unwrap().len() - before;
        assert!(seen >= 2 + 5, "day {day}: {seen}");
        w.tick(DAY);
    }
    // Each had a turn, and is good again once a check of it ends.
    let notes = Store::new(&w.setup.state_dir).load(false).unwrap().0;
    assert!(
        hanging
            .iter()
            .all(|c| notes.copies[&c.name].unsure.is_some())
    );
    w.reader.moody = None;
    let r = w.quiet(2).await.report;
    assert!(hanging.iter().all(|c| verdict(&r, c) == Some(true)));
}

/// It needs most of a day, and a new copy of its item is due daily, beside others' that hang: it
/// gets a whole day when its owner is first in line, and until then costs its item few checks. Also
/// if a check of it came to nothing before.
#[tokio::test]
async fn one_that_needs_most_of_a_day_gets_it() {
    for hung in [false, true] {
        let mut w = World::new().await;
        w.reader.hangs = TEN;
        let item = ItemId::random();
        let large = index(&mut w, item, "good slow").await;
        w.keep().await;
        w.tick(DAY);
        index(&mut w, item, "good").await;
        lose_and_return(&mut w, std::slice::from_ref(&large)).await;
        if hung {
            w.reader.moody = Some("good slow");
            assert_eq!(verdict(&w.keep().await.report, &large), Some(false));
            w.reader.moody = None;
            w.tick(DAY);
        }
        w.reader.slow = Duration::from_secs(2000);
        let (mut good, mut missed) = (None, 0);
        for day in 0..20 {
            for n in 0..3 {
                w.database_of(owner(n), ItemId::random(), "late").await;
            }
            let new = index(&mut w, item, "good").await;
            let r = w.keep().await.report;
            missed += usize::from(verdict(&r, &new).is_none());
            if verdict(&r, &large) == Some(true) {
                good = Some(day);
                break;
            }
            w.tick(DAY);
        }
        // Its week, then two places each of three others, and two days.
        assert!(good.is_some_and(|d| d <= 7 + 8), "{hung}: {good:?}");
        assert!(missed <= 8, "{hung}: {missed}");
    }
}

/// Five of one item, a new copy of it every day, and time for one check a day: the new ones miss
/// one day a week, also when the checks of the others end well.
#[tokio::test]
async fn an_items_new_copies_lose_one_day_a_week_to_them() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let mut old = Vec::new();
    for _ in 0..5 {
        old.push(index(&mut w, item, "good").await);
        w.keep().await;
        w.tick(DAY);
    }
    lose_and_return(&mut w, &old).await;
    w.setup.check_secs = 0;
    let mut missed = Vec::new();
    for day in 0..22 {
        let new = index(&mut w, item, "good").await;
        let r = w.keep().await.report;
        if verdict(&r, &new).is_none() {
            missed.push(day);
        }
        w.tick(DAY);
    }
    assert!(missed.len() >= 3, "{missed:?}");
    assert!(missed.windows(2).all(|d| d[1] - d[0] >= 7), "{missed:?}");
}

/// The only copy ever called good lost a file, and since it is whole again its check hangs. An
/// older one without a verdict may be all there is: it is kept however old, and as soon as
/// a check of it can end it has the item's second try of the day.
#[tokio::test]
async fn an_older_copy_without_a_verdict_is_kept_and_tried_beside_it() {
    let database = CopyKind::Item(ItemKind::Database);
    let mut w = World::new().await;
    w.reader.hangs = TEN;
    let db = ItemId::random();
    let older = w.database(db, "good older").await;
    w.reader.moody = Some("good older");
    w.keep().await;
    w.tick(DAY);
    let good = w.database(db, "good moody").await;
    let r = w.keep().await.report;
    assert_eq!(
        (verdict(&r, &older), verdict(&r, &good)),
        (None, Some(true))
    );
    w.tick(DAY);
    lose_and_return(&mut w, std::slice::from_ref(&good)).await;
    w.reader.down = vec![database];
    for day in 0..45 {
        let r = w.keep().await.report;
        assert_eq!(r.deletion, Deletion::On);
        assert_eq!(verdict(&r, &good), Some(false));
        assert!(w.whole(&older) && w.whole(&good), "day {day}");
        let kept = |a: &Alert| {
            matches!(a, Alert::Keeper { message }
                if message.contains("1 of its copies are kept past their 30 days"))
        };
        assert_eq!(r.alerts.iter().any(kept), day >= 27, "day {day}");
        w.tick(DAY);
    }
    w.reader.down.clear();
    w.reader.moody = Some("good moody");
    // Whichever of the two is first, the other is second.
    let before = w.reader.seen.lock().unwrap().len();
    let r = w.keep().await.report;
    assert_eq!(verdict(&r, &older), Some(true));
    assert!(w.reader.seen.lock().unwrap().len() <= before + 2);
    // Neither goes while the newer one's check comes to nothing, once a day.
    for day in 0..40 {
        w.tick(DAY);
        let before = w.reader.seen.lock().unwrap().len();
        let r = w.keep().await.report;
        assert!(w.whole(&older) && w.whole(&good), "day {day}");
        assert_eq!(verdict(&r, &good), Some(false));
        let seen = w.reader.seen.lock().unwrap().len() - before;
        assert!(seen <= 2, "day {day}: {seen}");
    }
}

/// Control-store copies among them, whose checks hang: the control store is still first every day,
/// its new copy is checked that day, and so is everyone else's.
#[tokio::test]
async fn the_control_store_stays_first() {
    let mut w = World::new().await;
    w.reader.hangs = TEN;
    // Somebody was in line before it.
    w.database_of(owner(0), ItemId::random(), "late").await;
    w.keep().await;
    w.tick(DAY);
    let mut old = Vec::new();
    for _ in 0..3 {
        old.push(w.control("good moody").await);
        w.keep().await;
        w.tick(DAY);
    }
    // Their loss is one only the server still knew of ([`losses::recall`]).
    let store = Store::new(&w.setup.state_dir);
    let mut notes = store.load(false).unwrap().0;
    for c in &old {
        losses::seen(&mut notes, &c.name, w.now - DAY, "gone");
    }
    store.save(&notes).unwrap();
    w.reader.moody = Some("good moody");
    for day in 0..16 {
        for n in 0..2 {
            w.database_of(owner(n), ItemId::random(), "late").await;
        }
        let new = [
            w.control("good").await,
            w.database_of(owner(9), ItemId::random(), "good").await,
        ];
        let before = w.reader.seen.lock().unwrap().len();
        let r = w.keep().await.report;
        for c in &new {
            assert_eq!(verdict(&r, c), Some(true), "day {day}");
        }
        let seen = w.reader.seen.lock().unwrap()[before..].to_vec();
        assert_eq!(seen[0].0, CopyKind::ControlStore, "day {day}");
        let control = seen.iter().filter(|s| s.0 == CopyKind::ControlStore);
        assert_eq!(control.count(), 2, "day {day}");
        w.tick(DAY);
    }
    w.reader.moody = None;
    let r = w.keep().await.report;
    assert!(old.iter().all(|c| verdict(&r, c) == Some(true)));
}

/// Two of one item, and the check of the first gets the run killed: the next run takes the other,
/// and says what became of the first.
#[tokio::test]
async fn one_whose_check_kills_the_run_gives_way() {
    struct Killer(Reader);
    #[async_trait]
    impl Checker for Killer {
        fn knows(&self, _: CopyKind) -> bool {
            true
        }
        async fn check(&self, c: CopyFiles<'_>, limit: Duration) -> Answer {
            if std::fs::read(c.main).unwrap() == b"good newer" {
                std::panic::resume_unwind(Box::new("killed"));
            }
            self.0.check(c, limit).await
        }
    }
    let mut w = World::new().await;
    let item = ItemId::random();
    let mut both = Vec::new();
    for text in ["good older", "good newer"] {
        both.push(index(&mut w, item, text).await);
        w.keep().await;
        w.tick(DAY);
    }
    lose_and_return(&mut w, &both).await;
    let killer = Killer(Reader::default());
    // It is tried after the other, and kills that run too.
    for _ in 0..2 {
        let ran = AssertUnwindSafe(run(&w.setup, Some(&killer), w.now)).catch_unwind();
        assert!(ran.await.is_err());
        w.tick(DAY);
    }
    let r = run(&w.setup, None, w.now).await.unwrap().report;
    assert_eq!(verdict(&r, &both[0]), Some(true));
    let name = crate::view::at(&both[1].name.record, &both[1].name.version_id);
    let told = |a: &Alert| {
        matches!(a, Alert::Keeper { message }
            if message.starts_with(&name) && message.contains("stopped while checking"))
    };
    assert!(r.alerts.iter().any(told));
}

/// More of one item than fit in a day, each longer than a turn: its owner is first in line, and
/// another's copy still has its turn that day, after one of them.
#[tokio::test]
async fn many_of_one_item_are_many_turns() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let mut old = Vec::new();
    for _ in 0..13 {
        old.push(index(&mut w, item, "good slow").await);
        w.keep().await;
        w.tick(DAY);
    }
    lose_and_return(&mut w, &old).await;
    w.reader.slow = Duration::from_secs(300);
    let other = w.database_of(owner(1), ItemId::random(), "good").await;
    let before = w.reader.seen.lock().unwrap().len();
    let r = w.keep().await.report;
    assert_eq!(verdict(&r, &other), Some(true));
    let seen = w.reader.seen.lock().unwrap()[before..].to_vec();
    assert_eq!(seen[1].0, CopyKind::Item(ItemKind::Database));
    // The rest of the day is the item's.
    assert!(seen.len() > 10, "{}", seen.len());
}
