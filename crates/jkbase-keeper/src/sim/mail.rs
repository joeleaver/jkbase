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

/// A mailbox that can't be read whole in the time there is: told good by some of it, and as such.
#[tokio::test]
async fn a_full_check_that_came_to_nothing_is_followed_by_one_of_some() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    w.mail(disk, "good").await;
    w.keep().await;
    w.tick(28 * DAY);
    w.mail(disk, "good too").await;
    w.reader.down = vec![MAIL];
    w.keep().await;
    w.tick(DAY);
    w.reader.down.clear();
    let before = w.reader.full.lock().unwrap().len();
    w.keep().await;
    let full = w.reader.full.lock().unwrap().clone();
    assert!(full[0] && full[1], "{full:?}");
    assert!(
        full.len() > before && !full[before..].contains(&true),
        "{full:?}"
    );
    let r = w.report();
    let told = r.verdicts.iter().map(|v| (v.good, v.why.as_deref()));
    assert!(told.clone().count() > 0);
    assert!(told.into_iter().all(|t| t == (true, Some(MAIL_SAID))));
    // The next month's is full again.
    w.tick(28 * DAY);
    w.keep().await;
    assert!(w.reader.full.lock().unwrap().last().unwrap());
}
