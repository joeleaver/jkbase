//! Things going wrong around the keeper: crashes at every request, lost notes, listings cut
//! short, clocks that disagree, copies arriving mid-run.

use super::*;
use crate::fake_s3::Fault;
use axum::http::Method;
use jkbase_backup::report::{Alert, Deletion};

/// A world with something to extend, delete and check on the next run.
async fn busy() -> (World, Sent, Sent) {
    let mut w = World::new().await;
    let (db, item) = (ItemId::random(), ItemId::random());
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    let old = w.files(item, 1, list, std::slice::from_ref(&part)).await;
    w.database(db, "good").await;
    w.keep().await;
    w.tick(DAY);
    let new_part = w.file("new part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&new_part)).await;
    w.files(item, 2, list, std::slice::from_ref(&new_part))
        .await;
    w.setup.deletion = false;
    w.quiet(32).await;
    w.setup.deletion = true;
    w.tick(DAY);
    let new = w.database(db, "good 2").await;
    (w, old, new)
}

/// Killed at any request, the next run finishes the work, and nothing kept is ever harmed.
#[tokio::test]
async fn a_crash_at_any_request_is_made_good_by_the_next_run() {
    let (mut w, old, new) = busy().await;
    let mut n = 0;
    loop {
        // Each run gets three requests further than the last, until one gets through. State
        // carries over: it is crash upon crash, not each on a fresh world.
        n += 3;
        let mut left = n;
        w.provider.lock().faults = Some(Box::new(move |_, _, _, _| {
            left -= 1;
            (left <= 0).then_some(Fault::Hang)
        }));
        let crashed = {
            tokio::select! {
                r = w.go() => { r.unwrap(); false }
                () = w.provider.hung.notified() => true,
            }
        };
        w.provider.lock().faults = None;
        w.check();
        if !crashed {
            break;
        }
        assert!(n < 1000);
    }
    assert!(n > 30, "only {n} requests");
    let done = w.keep().await;
    assert_eq!(done.problems, Vec::<String>::new());
    assert!(!w.there(&old) && w.whole(&new));
    // Nothing is left lying about: what remains is named by a copy, or is one.
    let kept: Vec<_> = w.sent.iter().filter(|c| w.there(c)).collect();
    for o in &w.provider.lock().objects {
        let file = (o.key.clone(), o.version.clone());
        let named = kept
            .iter()
            .any(|c| c.name.record == o.key || c.files.contains(&file));
        assert!(named, "{} is left", o.key);
    }
}

/// No notes, no deletion, until every item was checked again; a damaged file is the same.
#[tokio::test]
async fn lost_notes_stop_deletion_until_all_is_checked_again() {
    for damage in [false, true] {
        let (mut w, old, _) = busy().await;
        let notes = w.setup.state_dir.join("notes");
        match damage {
            false => std::fs::remove_file(&notes).unwrap(),
            true => {
                let mut b = std::fs::read(&notes).unwrap();
                *b.last_mut().unwrap() ^= 1;
                std::fs::write(&notes, b).unwrap();
            }
        }
        let retired = ItemId::random();
        w.database(retired, "late").await;
        w.note(retired).await;
        // One item can't be told: even a retired one holds everything up.
        let done = w.keep().await;
        assert!(
            done.problems[0].contains("notes are lost"),
            "{:?}",
            done.problems
        );
        let done = w.quiet(3).await;
        assert!(matches!(done.report.deletion, Deletion::Blocked(_)));
        assert!(w.there(&old) && w.provider.lock().deleted.is_empty());
        let late = w.sent.last().unwrap().clone();
        let good = w.database(retired, "good").await;
        w.note(retired).await;
        w.retired.insert(good.item);
        w.quiet(1).await;
        assert!(w.there(&old), "deleted in the run that finished checking");
        w.quiet(1).await;
        assert!(!w.there(&old) && w.whole(&late));
        assert_eq!(w.setup.state_dir.join("notes.damaged").exists(), damage);
    }
}

/// Whatever part of the listing fails, nothing is deleted; what was seen is still extended, no
/// copy is called bad, and the report claims nothing about files.
#[tokio::test]
async fn an_incomplete_listing_deletes_nothing() {
    type Hit = fn(&Method, &str, &str) -> bool;
    let cases: [(&str, bool, Hit); 6] = [
        ("a later page", false, |_, _, q| q.contains("key-marker=o")),
        ("the hourly bucket", true, |_, p, q| {
            p == "/hourly/" && q.contains("versions")
        }),
        ("a lock", true, |m, p, q| {
            m == Method::GET && p.contains("/o/") && q.contains("retention")
        }),
        ("a record", true, |m, p, q| {
            m == Method::GET && p.contains("/r/") && !q.contains("retention")
        }),
        ("a file", true, |m, p, q| {
            m == Method::GET && p.contains("/o/") && !q.contains("retention")
        }),
        ("the bucket's lock", true, |_, _, q| {
            q.contains("object-lock")
        }),
    ];
    for (what, listed, hit) in cases {
        let (mut w, old, _) = busy().await;
        let verdicts = w.report().verdicts.len();
        w.provider.lock().extended.clear();
        w.provider.lock().faults = Some(Box::new(move |_, m, p, q| {
            hit(m, p, q).then_some(Fault::Refuse)
        }));
        let done = w.keep().await;
        let r = &done.report;
        assert!(matches!(r.deletion, Deletion::Blocked(_)), "{what}");
        assert!(
            w.there(&old) && w.provider.lock().deleted.is_empty(),
            "{what}"
        );
        assert_eq!(r.listed.is_some(), listed, "{what}");
        assert!(r.verdicts.iter().all(|v| v.good), "{what}");
        assert!(r.verdicts.len() <= verdicts + 1, "{what}");
        if what != "a record" && what != "a later page" {
            assert!(!w.provider.lock().extended.is_empty(), "{what}");
        }
        w.provider.lock().faults = None;
        w.keep().await;
        assert!(!w.there(&old), "{what}: the next run didn't go on");
    }
}

/// Clocks that disagree, or one that went back: no lock is set and nothing goes.
#[tokio::test]
async fn a_clock_that_jumped_does_nothing_that_cannot_be_undone() {
    let (mut w, old, _) = busy().await;
    let right = w.now;
    w.provider.lock().extended.clear();
    for wrong in [
        right + 400 * DAY,
        right + 3600,
        right - 3600,
        right - 90 * DAY,
    ] {
        let done = run(&w.setup, Some(&w.reader), wrong).await.unwrap();
        assert!(matches!(done.report.deletion, Deletion::Blocked(_)));
        let s = w.provider.lock();
        assert!(s.extended.is_empty() && s.deleted.is_empty());
    }
    // Nor on the provider's word alone, if time went back since a run that was sure of it.
    w.provider.lock().now = right - 2 * DAY;
    let back = w.go().await.unwrap();
    let said = |p: &String| p.contains("before the last run");
    assert!(back.problems.iter().any(said), "{:?}", back.problems);
    assert!(w.provider.lock().extended.is_empty() && w.there(&old));
    // None of them is in the way of the next run with a right clock.
    w.provider.lock().now = right;
    let done = w.keep().await;
    assert_eq!(done.report.deletion, Deletion::On);
    assert!(done.extended > 0 && !w.there(&old));
}

/// A copy that arrives while the keeper is deleting protects the old file it names.
#[tokio::test]
async fn a_copy_arriving_mid_run_protects_what_it_names() {
    let (mut w, old, _) = busy().await;
    let (file, version) = old.files.last().unwrap().clone();
    let sealed = {
        // The old part again, under a new list no listing has shown yet.
        let s = w.provider.lock();
        let body = s.get(&old.name.record, &old.name.version_id).unwrap();
        body.body.clone()
    };
    let r = jkbase_backup::record::open_record(&w.setup.identity, &sealed).unwrap();
    let list = r
        .files
        .iter()
        .find(|f| f.role == FileRole::PartList)
        .unwrap();
    let parts = jkbase_backup::fetch_part_list(&w.setup.nightly, list, w.dir.path());
    let parts = parts.await.unwrap();
    // Made now, held back, and put in place at the first deletion.
    let new_list = w.list(&parts).await;
    let main = w.file("good again", FileRole::Main).await;
    let item = r.item;
    let all = vec![main, new_list];
    let again = CopyRecord::new_files(item, 3, CopySchedule::Nightly, w.now, all);
    let sent = w.record(&again, &parts, true).await;
    let held: Vec<_> = {
        let mut s = w.provider.lock();
        let mine = |o: &crate::fake_s3::Object| {
            o.key == sent.name.record || again.files.iter().any(|f| names::object(&f.id) == o.key)
        };
        let held = s.objects.iter().filter(|o| mine(o)).cloned().collect();
        s.objects.retain(|o| !mine(o));
        held
    };
    let mut held = Some(held);
    w.provider.lock().faults = Some(Box::new(move |s, m, _, _| {
        if m == Method::DELETE
            && let Some(held) = held.take()
        {
            s.objects.extend::<Vec<_>>(held);
        }
        None
    }));
    w.keep().await;
    w.provider.lock().faults = None;
    assert!(!w.there(&old), "nothing was deleted");
    assert!(w.provider.lock().has(&file, &version));
    assert!(w.whole(&sent));
}

/// Whatever a plan asks for, no request goes out for a lock beyond 30 days, nor for an hourly copy.
#[tokio::test]
async fn a_plan_that_breaks_the_rules_locks_nothing() {
    let mut w = World::new().await;
    w.database(ItemId::random(), "good").await;
    let mut inv = crate::scan::scan(&w.setup, w.dir.path()).await;
    let mut plan = crate::rules::Plan::default();
    let mut done = crate::act::Done::default();
    let far = w.now + 30 * DAY + 1;
    (plan.extend_copies, plan.extend_files) = (vec![(0, far)], vec![(0, far)]);
    crate::act::extend(&w.setup, &mut inv, &plan, w.now, &mut done).await;
    inv.copies[0].side = crate::view::Side::Hourly;
    (plan.extend_copies, plan.extend_files) = (vec![(0, w.now + DAY)], vec![]);
    crate::act::extend(&w.setup, &mut inv, &plan, w.now, &mut done).await;
    assert!(done.extended == 0 && !done.failures.is_empty());
    assert!(w.provider.lock().extended.is_empty());

    // The same plan within the rules does lock.
    inv.copies[0].side = crate::view::Side::Nightly;
    (plan.extend_copies, plan.extend_files) = (vec![(0, far - 1)], vec![(0, far - 1)]);
    w.tick(1);
    crate::act::extend(&w.setup, &mut inv, &plan, w.now, &mut done).await;
    assert_eq!(w.provider.lock().extended.len(), 2);
}

/// A copy the provider won't delete is still there: its files stay, and it isn't reported gone.
#[tokio::test]
async fn a_refused_delete_leaves_the_copy_whole() {
    let (mut w, old, _) = busy().await;
    w.provider.lock().faults = Some(Box::new(|_, m, p, _| {
        (m == Method::DELETE && p.contains("/r/")).then_some(Fault::Refuse)
    }));
    let done = w.keep().await;
    assert!(w.whole(&old));
    let said = |p: &String| p.contains("deletions were refused");
    assert!(done.problems.iter().any(said), "{:?}", done.problems);
    assert!(done.report.gone_copies.is_empty() && done.report.gone.is_empty());
    w.provider.lock().faults = None;
    w.keep().await;
    assert!(!w.there(&old));
}

/// A download the provider refuses says nothing about the copy: no verdict, and tried again.
#[tokio::test]
async fn a_provider_error_is_no_verdict() {
    let mut w = World::new().await;
    let c = w.database(ItemId::random(), "good").await;
    let main = format!("/{}", c.files[0].0);
    w.provider.lock().faults = Some(Box::new(move |_, m, p, q| {
        (m == Method::GET && p.ends_with(&main) && !q.contains("retention"))
            .then_some(Fault::Refuse)
    }));
    let done = w.keep().await;
    assert!(
        done.report.verdicts.is_empty(),
        "{:?}",
        done.report.verdicts
    );
    let said = |p: &String| p.contains("couldn't be checked");
    assert!(done.problems.iter().any(said), "{:?}", done.problems);
    w.provider.lock().faults = None;
    let done = w.quiet(1).await;
    assert!(done.report.verdicts.iter().all(|v| v.good) && done.report.verdicts.len() == 1);
}

/// A part read back last week isn't read again, but it must still be there.
#[tokio::test]
async fn a_copy_naming_a_vanished_file_is_bad() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    w.files(item, 1, list, std::slice::from_ref(&part)).await;
    w.keep().await;
    w.tick(8 * DAY);
    let list = w.list(std::slice::from_ref(&part)).await;
    let new = w.files(item, 2, list, std::slice::from_ref(&part)).await;
    let key = names::object(&part.id);
    w.provider.lock().objects.retain(|o| o.key != key);
    // Not `keep`: this world has lost a file, which is the point.
    let done = w.go().await.unwrap();
    let of_new = done.report.verdicts.iter().find(|v| v.copy == new.name);
    assert!(
        of_new.is_some_and(|v| !v.good),
        "{:?}",
        done.report.verdicts
    );
    assert!(matches!(done.report.deletion, Deletion::Blocked(_)));
}

/// Files of a copy once good are gone, or a locked copy is: someone else deletes.
#[tokio::test]
async fn losing_what_was_good_stops_deletion() {
    for record in [false, true] {
        let (mut w, old, new) = busy().await;
        w.keep().await;
        let again = w.database(ItemId::random(), "good").await;
        w.keep().await;
        assert!(!w.there(&old));
        let victim = match record {
            true => (again.name.record.clone(), again.name.version_id.clone()),
            false => again.files[0].clone(),
        };
        let before = w.provider.lock().deleted.len();
        w.provider.lock().objects.retain(|o| o.key != victim.0);
        w.sent.retain(|c| c.name != again.name);
        for _ in 0..3 {
            w.tick(DAY);
            let done = w.go().await.unwrap();
            assert!(matches!(done.report.deletion, Deletion::Blocked(_)));
        }
        assert_eq!(w.provider.lock().deleted.len(), before);
        assert!(w.whole(&new));
    }
}

/// Without a checker: locks go on, nothing is called good or bad, nothing is deleted, and it
/// is said aloud.
#[tokio::test]
async fn without_a_checker_nothing_is_pretended() {
    let mut w = World::new().await;
    let c = w.database(ItemId::random(), "good").await;
    for _ in 0..40 {
        w.tick(DAY);
        let done = run(&w.setup, None, w.now).await.unwrap();
        assert!(
            done.problems
                .iter()
                .any(|p| p.contains("without a checker"))
        );
        assert!(done.report.verdicts.is_empty());
        let told =
            |a: &Alert| matches!(a, Alert::Keeper { message } if message.contains("checker"));
        assert!(done.report.alerts.iter().any(told));
    }
    assert!(w.whole(&c) && w.provider.lock().deleted.is_empty());
    let s = w.provider.lock();
    assert!(s.get(&c.files[0].0, &c.files[0].1).unwrap().until > w.now + 29 * DAY);
}

/// What couldn't be told is tried again, and never held against the copy.
#[tokio::test]
async fn could_not_tell_is_no_verdict() {
    let mut w = World::new().await;
    w.database(ItemId::random(), "late").await;
    let done = w.quiet(3).await;
    assert!(done.report.verdicts.is_empty());
    assert_eq!(w.reader.seen.lock().unwrap().len(), 3);
    assert!(done.problems.iter().any(|p| p.contains("no room for a VM")));
}

/// A day's allowance smaller than the project: the parts are read over several days, none
/// twice, and another item has its turn meanwhile.
#[tokio::test]
async fn a_small_budget_is_shared_and_progress_kept() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let mut parts = Vec::new();
    for i in 0..30 {
        let text: String = (0..300)
            .map(|n| format!("{} ", (n * 7919 + i) % 9973))
            .collect();
        parts.push(w.file(&text, FileRole::Part).await);
    }
    let list = w.list(&parts).await;
    w.files(item, 1, list, &parts).await;
    let db = w.database(ItemId::random(), "good").await;
    w.setup.check_bytes = parts[0].sealed_size * 10;
    let mut days = 0;
    while w.keep().await.report.verdicts.len() < 2 {
        let r = w.report();
        assert!(r.verdicts.iter().all(|v| v.good));
        days += 1;
        assert!(days < 10, "never finished");
        assert!(days < 2 || r.verdicts.iter().any(|v| v.copy == db.name));
        w.tick(DAY);
    }
    assert!(days >= 2, "the budget was ignored");
}

/// Copies of a kind that came after this keeper: never good, never bad, never downloaded for a
/// check, and a person hears every day. The newest is kept, and other items go on as before.
#[tokio::test]
async fn a_kind_it_cannot_check_is_no_verdict_and_alerts() {
    let mut w = World::new().await;
    let (disk, db) = (ItemId::random(), ItemId::random());
    let old_db = w.database(db, "good 1").await;
    w.keep().await;
    w.tick(DAY);
    w.database(db, "good 2").await;
    let kind = CopyKind::Item(ItemKind::Disk);
    w.reader.unknown = Some(kind);
    let mut copies = Vec::new();
    // "bad" and "good" alike: nobody looks.
    for text in ["bad", "good"] {
        w.tick(60);
        let main = w.file(text, FileRole::Main).await;
        let r = CopyRecord::new(disk, ItemKind::Disk, w.now, vec![main]);
        copies.push(w.record(&r, &[], false).await);
    }
    for _ in 0..45 {
        let done = w.quiet(1).await;
        let of_disk = |c: &CopyName| copies.iter().any(|s| s.name == *c);
        assert!(!done.report.verdicts.iter().any(|v| of_disk(&v.copy)));
        let name = &copies[1].name.record;
        let told = |a: &Alert| {
            matches!(a, Alert::Keeper { message }
                if message.contains(name) && message.contains("can't check"))
        };
        assert!(done.report.alerts.iter().any(told));
        assert_eq!(done.report.deletion, Deletion::On);
    }
    assert!(w.reader.seen.lock().unwrap().iter().all(|s| s.0 != kind));
    assert!(w.whole(&copies[1]) && !w.there(&copies[0]) && !w.there(&old_db));
}
