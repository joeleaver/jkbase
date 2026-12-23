//! What a report may not say, and what may not go without one: only what the first report names
//! is deleted, a loss is told the day it is seen, and nothing there is called gone.

use super::*;
use crate::checker::Checker;
use crate::rules::Verdicts;
use crate::tell::{Intent, What};
use crate::{act, scan};
use jkbase_backup::report::Deletion;

/// With more due than was told, only what was told goes; with nothing told, nothing.
#[tokio::test]
async fn only_what_was_told_is_deleted() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let first = w.database(item, "good 1").await;
    w.tick(2 * DAY);
    let second = w.database(item, "good 2").await;
    w.tick(40 * DAY);
    let newest = w.database(item, "good 3").await;
    let good = crate::rules::Known {
        good: Some(true),
        ever_good: true,
        ..Default::default()
    };
    let v: Verdicts = [(newest.name.clone(), good)].into();
    let mut inv = scan::scan(&w.setup, w.dir.path()).await;
    // All that is due now; and what was when the second copy was a day too young.
    let all = Intent::of(&mut inv, &v, &v, w.now).all();
    let part = Intent::of(&mut inv, &v, &v, second.uploaded + 29 * DAY);
    let copies = |all: &[What]| all.iter().filter(|w| matches!(w, What::Copy(_))).count();
    assert_eq!((copies(&all), copies(&part.all())), (2, 1));
    assert_eq!((all.len(), part.all().len()), (4, 2));

    let clock = Clock::from(w.now);
    for (intent, goes) in [(Intent::default(), false), (part, true)] {
        let mut done = act::Done::default();
        act::delete(
            &w.setup,
            w.dir.path(),
            &mut inv,
            &v,
            intent,
            &clock,
            &mut done,
        )
        .await;
        assert_eq!((&done.blocked, &done.failures), (&vec![], &vec![]));
        let deleted = w.provider.lock().deleted.len();
        assert_eq!(deleted, if goes { 2 } else { 0 });
        assert_eq!(w.there(&first), !goes);
        assert!(w.whole(&second) && w.whole(&newest));
    }
}

/// A copy that only this run's own check makes superfluous stays until the next run.
#[tokio::test]
async fn what_todays_check_makes_due_waits_a_day() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let old = w.database(db, "good 1").await;
    w.keep().await;
    w.tick(DAY);
    w.database(db, "good 2").await;
    w.tick(40 * DAY);
    // Or its lock, extended first, would keep it for another month.
    let key = old.name.record.clone();
    w.provider.lock().faults = Some(Box::new(move |_, m, p, _| {
        (m == Method::PUT && p.ends_with(&key)).then_some(Fault::Refuse)
    }));
    let done = w.keep().await;
    assert_eq!(done.report.deletion, Deletion::On);
    assert_eq!(done.report.verdicts.iter().filter(|v| v.good).count(), 2);
    assert!(w.there(&old), "it went by a verdict nobody had been told");
    w.provider.lock().faults = None;
    w.quiet(1).await;
    assert!(!w.there(&old));
}

/// A good copy loses a file at the provider: no report from then on calls it good, nor its item,
/// also on days without a check of it or with no checker at all.
#[tokio::test]
async fn a_loss_is_told_the_same_day() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    let c = w.files(item, 1, list, std::slice::from_ref(&part)).await;
    w.keep().await;
    let lost = {
        let key = names::object(&part.id);
        let mut s = w.provider.lock();
        let at = s.objects.iter().position(|o| o.key == key).unwrap();
        s.objects.remove(at)
    };
    let of = |o: &Outcome| {
        let mut all = o.report.verdicts.iter();
        all.find(|v| v.copy == c.name).cloned()
    };
    // By a clock that is wrong too, but not as of then: that would outlast all other verdicts.
    let o = run(&w.setup, Some(&w.reader), w.now + 400 * DAY);
    let v = of(&o.await.unwrap()).unwrap();
    assert!(!v.good && v.checked_unix <= w.now, "{v:?}");
    for day in 1..=10 {
        w.tick(DAY);
        let checker: Option<&dyn Checker> = (day % 2 == 0).then_some(&w.reader);
        let o = run(&w.setup, checker, w.now).await.unwrap();
        let v = of(&o).unwrap();
        assert!(!v.good && v.checked_unix > c.uploaded, "day {day}: {v:?}");
        let bad = |a: &Alert| matches!(a, Alert::BadCopy { copy, .. } if *copy == c.name);
        assert!(o.report.alerts.iter().any(bad), "day {day}");
        assert!(matches!(o.report.deletion, Deletion::Blocked(_)));
    }
    // There again, it is good once more ([`super::losses`] goes day by day).
    w.provider.lock().objects.push(lost);
    w.tick(DAY);
    assert!(of(&w.keep().await).unwrap().good);
}

/// Each run is killed while it checks: the next begins with another item, or the one that kills it
/// would keep all others from ever being checked.
#[tokio::test]
async fn a_check_that_kills_the_run_is_not_first_again() {
    struct Killer(Mutex<BTreeSet<String>>);
    #[async_trait]
    impl Checker for Killer {
        fn knows(&self, _: CopyKind) -> bool {
            true
        }
        async fn check(&self, c: CopyFiles<'_>, _: Duration) -> Answer {
            let main = std::fs::read_to_string(c.main).unwrap();
            self.0.lock().unwrap().insert(main);
            std::panic::resume_unwind(Box::new("killed"))
        }
    }
    let mut w = World::new().await;
    for n in 0..3 {
        w.database(ItemId::random(), &format!("good {n}")).await;
    }
    let killer = Killer(Mutex::default());
    for _ in 0..3 {
        w.tick(DAY);
        let r = AssertUnwindSafe(run(&w.setup, Some(&killer), w.now)).catch_unwind();
        assert!(r.await.is_err());
    }
    assert_eq!(killer.0.lock().unwrap().len(), 3);
}

/// Killed before its first deletion; the next run can't fetch a record it had named.
#[tokio::test]
async fn a_record_not_served_is_not_told_gone() {
    let mut w = full().await;
    let saved = Saved::of(&w);
    let mut at = 0;
    let named = loop {
        at += 1;
        saved.restore(&mut w);
        harmed(&w, Harm::Kill, at).await;
        let last = reports(&w).pop().unwrap();
        let nothing_went = w.provider.lock().deleted.is_empty();
        let mut copies = last.deleting.copies.into_iter();
        let record = copies.find(|c| c.record.starts_with(names::RECORDS));
        if let Some(c) = record.filter(|_| nothing_went) {
            break c;
        }
    };
    let key = named.record.clone();
    w.provider.lock().faults = Some(Box::new(move |_, m, p, q| {
        let hit = m == Method::GET && p.ends_with(&key) && !q.contains("retention");
        hit.then_some(Fault::Refuse)
    }));
    let o = w.go().await.unwrap();
    assert!(w.provider.lock().has(&named.record, &named.version_id));
    no_lies(&w, &reports(&w), "not served");
    assert_eq!(o.report.deleting.copies, [named]);
    let lost = |p: &String| p.contains("copies are gone whose locks still run");
    assert!(!o.problems.iter().any(lost), "{:?}", o.problems);
    // Served again, it goes, and is told to have.
    w.provider.lock().faults = None;
    for _ in 0..2 {
        w.go().await.unwrap();
    }
    assert!(!w.provider.lock().deleted.is_empty());
    assert_eq!(untold(&w, &reports(&w), false), []);
}

/// Killed before or after a file is deleted, and another version sent under its name: the next
/// run says that the first has gone if it has, and only then.
#[tokio::test]
async fn a_name_used_again_after_a_kill_is_told() {
    let mut w = full().await;
    let saved = Saved::of(&w);
    for went in [true, false] {
        let mut at = 0;
        let file = loop {
            at += 1;
            saved.restore(&mut w);
            harmed(&w, Harm::KillAfter, at).await;
            let Some(last) = reports(&w).pop() else {
                continue;
            };
            let s = w.provider.lock();
            // One told by its id alone.
            let told = |k: &str, v: &str| {
                let id = names::parse_object(k);
                id.is_some_and(|id| last.deleting.files.contains(&id))
                    && !last.deleting.others.contains(&label(k, v))
            };
            let mut deleted = s.deleted.iter().filter(|(k, v)| told(k, v));
            let mut there = s.objects.iter().filter(|o| told(&o.key, &o.version));
            let found = match went {
                true => deleted.next().map(|(k, _)| k.clone()),
                false => there.next().map(|o| o.key.clone()),
            };
            if let Some(key) = found {
                break key;
            }
        };
        w.provider
            .lock()
            .put("nightly", &file, "again".into(), false);
        let o = w.go().await.unwrap();
        let all = reports(&w);
        no_lies(&w, &all, "used again");
        let line = format!("{file}: an earlier version");
        assert_eq!(o.report.gone_others.contains(&line), went, "{went}");
        let id = names::parse_object(&file).unwrap();
        assert!(!o.report.gone.contains(&id) && o.report.deleting.is_empty());
    }
}

/// One run with the machine's clock years ahead: it says so and does nothing, and the runs after
/// it extend locks as ever.
#[tokio::test]
async fn a_wrong_clock_harms_no_later_run() {
    let mut w = World::new().await;
    let c = w.database(ItemId::random(), "good").await;
    w.keep().await;
    let ahead = w.now + 3650 * DAY;
    let o = run(&w.setup, Some(&w.reader), ahead).await.unwrap();
    let said = |p: &String| p.contains("the clock says");
    assert!(o.problems.iter().any(said), "{:?}", o.problems);
    assert!(w.provider.lock().deleted.is_empty());
    let done = w.quiet(35).await;
    assert_eq!(done.report.deletion, Deletion::On);
    let s = w.provider.lock();
    let until = s.get(&c.name.record, &c.name.version_id).unwrap().until;
    assert!(until > w.now + 28 * DAY);
}
