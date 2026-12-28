//! Copies of mail VMs' disks: one file each, checked as apps' disks are, some of their letters
//! each week and all of them every four.

use super::*;
use jkbase_backup::report::{Alert, Deletion};

const MAIL: CopyKind = CopyKind::Item(ItemKind::Mail);

#[tokio::test]
async fn mail_is_checked_at_first_and_then_weekly_and_read_in_full_each_month() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    for day in 0..85 {
        w.mail(disk, &format!("good {day}")).await;
        w.keep().await;
        assert_eq!(w.reader.seen.lock().unwrap().len(), 1 + day / 7);
        w.tick(DAY);
    }
    let seen = w.reader.seen.lock().unwrap();
    assert!(seen.iter().all(|s| *s == (MAIL, 0, None)));
    let full = w.reader.full.lock().unwrap();
    assert!(full[0]);
    // The months are the calendar's: once in each four weeks after the first.
    assert!(
        full[1..]
            .windows(4)
            .all(|m| m.iter().filter(|f| **f).count() == 1),
        "{full:?}"
    );
}

/// Or what a full check found would be good the next day, for want of looking.
#[tokio::test]
async fn after_a_bad_one_every_check_is_full_and_the_last_good_one_stays() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    let good = w.mail(disk, "good").await;
    w.keep().await;
    w.tick(7 * DAY);
    w.mail(disk, "bad").await;
    w.keep().await;
    let before = w.reader.full.lock().unwrap().len();
    for _ in 0..40 {
        w.tick(DAY);
        w.mail(disk, "bad").await;
        w.keep().await;
    }
    let full = w.reader.full.lock().unwrap()[before..].to_vec();
    assert!(full.len() >= 40 && full.iter().all(|f| *f), "{full:?}");
    assert!(w.whole(&good));
    assert_eq!(w.report().deletion, Deletion::On);
}

/// As from a mail server too new or too old for it, or a torn log.
#[tokio::test]
async fn a_mail_copy_not_told_gets_no_verdict_and_stays() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    w.reader.down = vec![MAIL];
    let mut copies = Vec::new();
    for day in 0..40 {
        copies.push(w.mail(disk, &format!("good {day}")).await);
        w.keep().await;
        w.tick(DAY);
    }
    let r = w.report();
    assert!(r.verdicts.is_empty(), "{:?}", r.verdicts);
    let told = |a: &Alert| matches!(a, Alert::Keeper { message } if message.contains("couldn't be checked"));
    assert!(r.alerts.iter().any(told), "{:?}", r.alerts);
    assert!(copies.iter().all(|c| w.whole(c)));
}

/// A mail record that names parts is from a later server: nothing is deleted.
#[tokio::test]
async fn a_mail_record_with_parts_stops_all_deletion() {
    let w = World::new().await;
    let main = w.file("good", FileRole::Main).await;
    let part = w.file("a letter", FileRole::Part).await;
    let later = CopyRecord::new(ItemId::random(), ItemKind::Mail, w.now, vec![main, part]);
    let json = serde_json::to_vec(&later).unwrap();
    let sealed = jkbase_seal::envelope::seal(&[&w.setup.identity.to_public()], &json).unwrap();
    w.provider
        .lock()
        .put("nightly", &names::new_record(), sealed, false);
    let r = w.go().await.unwrap().report;
    assert!(matches!(r.deletion, Deletion::Blocked(_)));
}

/// What the checks from here on were asked to read in full.
async fn fulls(w: &mut World, days: usize) -> Vec<bool> {
    let before = w.reader.full.lock().unwrap().len();
    for _ in 0..days {
        w.keep().await;
        w.tick(DAY);
    }
    w.reader.full.lock().unwrap()[before..].to_vec()
}

/// A mailbox that can't be read whole in the time there is: told good by some of it, and as such.
#[tokio::test]
async fn a_full_check_that_takes_too_long_is_followed_by_one_of_some() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    w.reader.big = vec![MAIL];
    w.mail(disk, "good").await;
    assert_eq!(fulls(&mut w, 2).await, [true, false]);
    let r = w.report();
    let told: Vec<_> = r
        .verdicts
        .iter()
        .map(|v| (v.good, v.why.as_deref()))
        .collect();
    assert_eq!(told, [(true, Some(MAIL_SAID))]);
    // The next month's is full again.
    w.tick(28 * DAY);
    assert_eq!(fulls(&mut w, 2).await, [true, false]);
    // After a bad one too, or it would never be told again.
    w.mail(disk, "bad").await;
    w.tick(7 * DAY);
    let after = fulls(&mut w, 1).await;
    assert!(!after[0], "{after:?}");
    w.mail(disk, "good again").await;
    let after = fulls(&mut w, 2).await;
    assert!(after[0] && after.contains(&false), "{after:?}");
    assert!(w.report().verdicts.iter().any(|v| v.good));
}

/// No socket or no room says nothing of the time it takes.
#[tokio::test]
async fn a_full_check_that_failed_otherwise_is_full_the_next_time() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    w.mail(disk, "good").await;
    assert_eq!(fulls(&mut w, 1).await, [true]);
    w.tick(28 * DAY);
    w.mail(disk, "good too").await;
    w.reader.down = vec![MAIL];
    let failed = fulls(&mut w, 1).await;
    assert!(
        !failed.is_empty() && failed.iter().all(|f| *f),
        "{failed:?}"
    );
    w.reader.down.clear();
    assert!(fulls(&mut w, 1).await[0]);
}

/// The run's first check failed, its second was good and full: the next month's is due as ever.
#[tokio::test]
async fn a_failure_before_a_good_verdict_of_the_same_run_costs_no_full_check() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    w.reader.moody = Some("good, moody");
    w.mail(disk, "good").await;
    w.tick(60);
    w.mail(disk, "good, moody").await;
    assert_eq!(fulls(&mut w, 1).await, [true, true]);
    w.tick(28 * DAY);
    assert!(fulls(&mut w, 1).await[0]);
}

/// Told as a fact of its own, not only in words nobody may parse.
#[tokio::test]
async fn what_is_missing_and_what_was_read_are_reported_as_such() {
    for (text, missing, whole) in [
        ("good, cut", true, false),
        ("good", false, false),
        ("good, whole", false, true),
        ("good, cut, whole", true, true),
    ] {
        let mut w = World::new().await;
        w.mail(ItemId::random(), text).await;
        w.keep().await;
        let v = &w.report().verdicts[0];
        assert_eq!(
            (v.good, v.newest_may_be_missing, v.whole_store),
            (true, missing, whole)
        );
    }
}

/// Reports of other kinds are as they were before there was such a thing, whatever a VM says that
/// a copy may have taken over: a server from then refuses any other.
#[tokio::test]
async fn a_disks_and_a_databases_report_say_nothing_of_it() {
    let mut w = World::new().await;
    w.disk(ItemId::random(), "good, cut, whole").await;
    w.database(ItemId::random(), "good, cut, whole").await;
    w.keep().await;
    let r = w.report();
    assert_eq!(r.verdicts.len(), 2);
    let json = serde_json::to_string(&r).unwrap();
    assert!(
        !json.contains("newest")
            && !json.contains("whole_store")
            && json.matches(r#""checked_unix""#).count() == 2
    );
}
