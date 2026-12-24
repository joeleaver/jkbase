//! Ordinary days: copies come nightly, are checked, kept, and go.

use super::*;
use jkbase_backup::report::{Alert, Deletion};

#[tokio::test]
async fn seventy_days_of_a_database_files_and_the_control_store() {
    let mut w = World::new().await;
    let (db, files) = (ItemId::random(), ItemId::random());
    let mut parts = Vec::new();
    let mut lists: Vec<FileRef> = Vec::new();
    let mut per_day = Vec::new();
    for day in 0..70u64 {
        // A part a day; every tenth day the project deletes all it had and lists afresh.
        if day % 10 == 0 {
            parts.clear();
        }
        parts.push(w.file(&format!("part {day}"), FileRole::Part).await);
        let list = w.list(&parts).await;
        lists.push(list.clone());
        w.files(files, day + 1, list, &parts).await;
        w.database(db, &format!("good {day}")).await;
        w.control("good").await;
        w.tick(3600);
        let done = w.keep().await;
        if day > 0 {
            assert_eq!(done.problems, Vec::<String>::new(), "day {day}");
            assert_eq!(done.report.deletion, Deletion::On);
        }
        per_day.push(w.provider.lock().objects.len());
        w.tick(DAY - 3600);
    }
    // Nothing piles up: the parts come and go in tens of days, and beyond that it is level.
    assert_eq!(per_day[69], per_day[49], "{per_day:?}");
    // 30 days of copies, today's included, and the one whose lock runs an hour more.
    let left = w.sent.iter().filter(|c| w.there(c)).count();
    assert!((90..=96).contains(&left), "{left}");
    // Files no copy names have gone, old lists too.
    let s = w.provider.lock();
    assert!(!s.has(&names::object(&lists[0].id), &lists[0].version_id));
    drop(s);
    let r = w.report();
    assert!(r.verdicts.iter().all(|v| v.good));
    assert!(r.alerts.is_empty(), "{:?}", r.alerts);
    assert!(!r.gone.is_empty() && !r.gone_copies.is_empty());
    // Every index and control store was opened, with its parts and sequence; the database weekly.
    let seen = w.reader.seen.lock().unwrap();
    let of = |k| seen.iter().filter(|s| s.0 == k).count();
    assert_eq!(of(CopyKind::ControlStore), 70);
    assert_eq!(of(CopyKind::Item(ItemKind::Files)), 70);
    assert_eq!(of(CopyKind::Item(ItemKind::Database)), 10);
    assert!(seen.contains(&(CopyKind::Item(ItemKind::Files), 3, Some(13))));
}

/// Backups stop: the last good copy outlives every lock it was sent with, and a person hears.
#[tokio::test]
async fn the_newest_good_copy_stays_however_old() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let old = w.database(db, "good 1").await;
    w.keep().await;
    w.tick(DAY);
    let last = w.database(db, "good 2").await;
    let bad = w.database(db, "bad").await;
    let done = w.quiet(100).await;
    assert!(w.whole(&last) && !w.there(&old) && !w.there(&bad));
    let subject = Subject::Item(db);
    let (last_unix, last_good_unix) = (last.uploaded, Some(last.uploaded));
    let alerts = &done.report.alerts;
    assert!(alerts.contains(&Alert::NoNewCopy { subject, last_unix }));
    assert!(alerts.contains(&Alert::NoGoodCopy {
        subject,
        last_good_unix
    }));
    // Its lock is always 30 days ahead.
    let s = w.provider.lock();
    let o = s.get(&last.files[0].0, &last.files[0].1).unwrap();
    assert!(o.until + 7200 >= w.now + 30 * DAY);
}

#[tokio::test]
async fn while_none_is_good_the_newest_stays() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let a = w.database(db, "bad 1").await;
    w.tick(60);
    let b = w.database(db, "bad 2").await;
    let done = w.quiet(60).await;
    assert!(w.whole(&b) && !w.there(&a));
    let bad = |a: &Alert| matches!(a, Alert::BadCopy { copy, .. } if *copy == b.name);
    assert!(done.report.alerts.iter().any(bad));
    let why = done.report.verdicts[0].why.as_deref();
    assert_eq!(why, Some("it doesn't open?"));
}

#[tokio::test]
async fn a_retired_item_goes_after_thirty_days_and_its_files_with_it() {
    let mut w = World::new().await;
    let (db, other) = (ItemId::random(), ItemId::random());
    let c = w.database(db, "good").await;
    let stays = w.database(other, "good").await;
    w.quiet(20).await;
    let note = w.note(db).await;
    w.retired.insert(Subject::Item(db));
    let retired = w.now;
    w.quiet(29).await;
    assert!(w.whole(&c));
    // Extension stopped at the note: no lock runs beyond the day its copies go.
    let locked = w
        .provider
        .lock()
        .get(&c.files[0].0, &c.files[0].1)
        .unwrap()
        .until;
    assert!(locked <= retired + 30 * DAY);
    let done = w.quiet(2).await;
    assert!(!w.there(&c) && w.whole(&stays));
    assert!(!w.provider.lock().has(&c.files[0].0, &c.files[0].1));
    let id = names::parse_object(&c.files[0].0).unwrap();
    assert!(!done.report.listed.unwrap().contains(&id));
    w.quiet(1).await;
    assert!(!w.provider.lock().has(&note.0, &note.1), "the note stayed");
}

#[tokio::test]
async fn hourly_copies_go_after_two_days_and_protect_what_they_name() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    w.files(item, 1, list.clone(), std::slice::from_ref(&part))
        .await;
    w.keep().await;
    // Its own index and list are in the hourly bucket, the nightly list where it was.
    let src = w.dir.path().join("src");
    std::fs::write(&src, "good hourly").unwrap();
    let sent = w
        .hourly
        .send_file(&w.key, &src, Encoding::Zstd, FileRole::Main);
    let main = sent.await.unwrap();
    let new = w.file("newer part", FileRole::Part).await;
    let own = w.hourly.send_part_list(&w.key, vec![new]).await.unwrap();
    let all = vec![main.clone(), own.clone(), list.clone()];
    let r = CopyRecord::new_files(item, 2, CopySchedule::Hourly, w.now, all);
    let (name, put) = w.hourly.send_record(&r).await.unwrap();
    w.quiet(1).await;
    let there = |w: &World| {
        let s = w.provider.lock();
        [&main, &own]
            .map(|f| s.has(&names::object(&f.id), &f.version_id))
            .iter()
            .all(|t| *t)
            && s.has(&name, &put.version_id)
    };
    assert!(there(&w));
    let done = w.quiet(2).await;
    let s = w.provider.lock();
    assert!(!s.has(&name, &put.version_id));
    assert!(!s.has(&names::object(&main.id), &main.version_id));
    assert!(s.has(&names::object(&list.id), &list.version_id));
    // Never checked: no verdict but the nightly copy's.
    assert_eq!(done.report.verdicts.len(), 1);
    assert!(!done.report.listed.unwrap().contains(&main.id));
}

/// The switch: nothing goes, while every lock is still kept up.
#[tokio::test]
async fn with_deletion_off_locks_are_still_extended() {
    let mut w = World::new().await;
    w.setup.deletion = false;
    let db = ItemId::random();
    let a = w.database(db, "good 1").await;
    w.tick(DAY);
    let b = w.database(db, "good 2").await;
    let done = w.quiet(40).await;
    assert_eq!(done.report.deletion, Deletion::Off);
    assert!(w.provider.lock().deleted.is_empty() && w.there(&a));
    let s = w.provider.lock();
    assert!(s.get(&b.name.record, &b.name.version_id).unwrap().until > w.now + 29 * DAY);
}

#[tokio::test]
async fn a_dry_run_says_what_would_go_and_changes_nothing() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let a = w.database(db, "good 1").await;
    w.tick(DAY);
    w.database(db, "good 2").await;
    w.setup.deletion = false;
    w.quiet(35).await;
    w.tick(DAY);
    let state = |w: &World| {
        let mut files: Vec<_> = std::fs::read_dir(&w.setup.state_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_file())
            .map(|p| (std::fs::read(&p).unwrap(), p))
            .collect();
        files.sort();
        let s = w.provider.lock();
        (files, s.objects.len(), s.extended.len(), s.deleted.len())
    };
    let before = state(&w);
    let lines = crate::run::dry_run(&w.setup, Some(&w.reader), w.now)
        .await
        .unwrap();
    assert!(state(&w) == before, "a dry run changed something");
    let said = |what: String| lines.iter().any(|l| l.starts_with(&what));
    assert!(said("deletion is off".into()), "{lines:?}");
    assert!(said(format!("delete {}@", a.name.record)));
    assert!(said(format!("delete {}@", a.files[0].0)));
    assert!(lines.iter().any(|l| l.starts_with("extend o/")));
}

/// Dropping most of what is kept is heard of the same day, once, well before anything goes.
#[tokio::test]
async fn a_large_deletion_sends_one_email() {
    let mut w = World::new().await;
    let items: Vec<ItemId> = (0..5).map(|_| ItemId::random()).collect();
    for i in &items {
        w.database(*i, "good").await;
    }
    w.keep().await;
    assert!(w.quiet(2).await.report.large_deletion.is_none());
    let c = w.sent[0].clone();
    w.note(items[0]).await;
    w.retired.insert(c.item);
    let email = w.quiet(1).await.report.large_deletion.unwrap();
    assert!(email.subject.contains("1 items"), "{}", email.subject);
    assert!(email.body.contains(&items[0].to_hex()), "{}", email.body);
    assert!(w.whole(&c));
    assert!(w.keep().await.report.large_deletion.is_none());
    assert!(w.quiet(5).await.report.large_deletion.is_none());
}

/// Between two weekly checks a bad copy lands on top of unchecked good ones: the newest that
/// opens is found the same day, and that one is what stays.
#[tokio::test]
async fn after_a_bad_copy_the_unchecked_ones_before_it_are_tried() {
    let mut w = World::new().await;
    let db = ItemId::random();
    for n in 0..7 {
        w.database(db, &format!("good {n}")).await;
        w.keep().await;
        w.tick(DAY);
    }
    let last = w.sent.last().unwrap().clone();
    let bad = w.database(db, "bad").await;
    let r = w.keep().await.report;
    let verdict = |c: &Sent| r.verdicts.iter().find(|v| v.copy == c.name).map(|v| v.good);
    assert_eq!((verdict(&bad), verdict(&last)), (Some(false), Some(true)));
    // The one before was not worth reading any more.
    assert_eq!(r.verdicts.len(), 3);
    w.quiet(60).await;
    assert!(w.whole(&last));
}
