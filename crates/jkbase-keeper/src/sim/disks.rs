//! Copies of apps' disks: one file each, and the two rules they rest on
//! (docs/disk-backups-design.md, "What the first version needs now").

use super::*;
use jkbase_backup::report::{Alert, Deletion};

const DISK: CopyKind = CopyKind::Item(ItemKind::Disk);

/// The first copy is checked, then one a week.
#[tokio::test]
async fn a_disk_is_checked_at_first_and_then_weekly() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    for day in 0..22 {
        w.disk(disk, &format!("good {day}")).await;
        w.keep().await;
        assert_eq!(w.reader.seen.lock().unwrap().len(), 1 + day / 7);
        w.tick(DAY);
    }
    let seen = w.reader.seen.lock().unwrap();
    assert!(seen.iter().all(|s| *s == (DISK, 0, None)));
}

/// A damaged live disk makes every copy bad: the last good one stays, however old, and the
/// verdict goes to the server, whose words to the owner are its own.
#[tokio::test]
async fn while_every_copy_is_bad_the_last_good_one_stays() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    let older = w.disk(disk, "good 1").await;
    w.keep().await;
    w.tick(7 * DAY);
    let last = w.disk(disk, "good 2").await;
    w.keep().await;
    for _ in 0..60 {
        w.tick(DAY);
        w.disk(disk, "bad").await;
        w.keep().await;
    }
    assert!(w.whole(&last) && !w.there(&older));
    let r = w.report();
    assert!(r.verdicts.iter().any(|v| v.good && v.copy == last.name));
    assert!(r.verdicts.iter().any(|v| !v.good));
    assert_eq!(r.deletion, Deletion::On);
}

/// A bad verdict on a disk's newest copy says nothing yet about the disk: it is the same for one
/// lost or altered at the provider, which no VM ever opens, as for a copy of a damaged disk.
#[tokio::test]
async fn a_lost_copy_and_a_damaged_disk_get_the_same_verdict() {
    #[derive(Debug, PartialEq)]
    enum Harm {
        Lost,
        Altered,
        Disk,
    }
    for harm in [Harm::Lost, Harm::Altered, Harm::Disk] {
        let mut w = World::new().await;
        let disk = ItemId::random();
        let last = w.disk(disk, "good 1").await;
        w.keep().await;
        w.tick(7 * DAY);
        let text = if harm == Harm::Disk { "bad" } else { "good 2" };
        let newest = w.disk(disk, text).await;
        let key = newest.files[0].0.clone();
        match harm {
            Harm::Lost => w.provider.lock().objects.retain(|o| o.key != key),
            Harm::Altered => {
                let mut s = w.provider.lock();
                let o = s.objects.iter_mut().find(|o| o.key == key).unwrap();
                *o.body.last_mut().unwrap() ^= 1;
            }
            Harm::Disk => {}
        }
        let r = w.go().await.unwrap().report;
        let good = |c: &Sent| r.verdicts.iter().find(|v| v.copy == c.name).unwrap().good;
        assert!(good(&last) && !good(&newest), "{harm:?}");
        let opened = w.reader.seen.lock().unwrap().len();
        // The last good one twice, as it is looked at again once a newer one is bad.
        assert_eq!(opened, 2 + (harm == Harm::Disk) as usize, "{harm:?}");
        assert!(w.whole(&last), "{harm:?}");
    }
}

/// Or each check would write out an app's whole disk.
#[tokio::test]
async fn a_disks_empty_space_is_not_written_out() {
    let mut w = World::new().await;
    let text = format!("good{}", "\0".repeat(8 << 20));
    w.disk(ItemId::random(), &text).await;
    w.keep().await;
    assert_eq!(w.reader.seen.lock().unwrap().len(), 1);
    let took = *w.reader.took.lock().unwrap();
    assert!(took < 1 << 20, "{took} bytes");
}

/// Rule 1: a copy whose check comes to nothing is neither good nor bad. It is kept, a person
/// hears of it, and once the check works it is judged.
#[tokio::test]
async fn a_disk_that_cannot_be_checked_gets_no_verdict_and_stays() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    w.reader.down = vec![DISK];
    let mut copies = Vec::new();
    for day in 0..40 {
        copies.push(w.disk(disk, &format!("good {day}")).await);
        w.keep().await;
        w.tick(DAY);
    }
    let r = w.report();
    assert!(r.verdicts.is_empty(), "{:?}", r.verdicts);
    let told = |a: &Alert| matches!(a, Alert::Keeper { message } if message.contains("couldn't be checked"));
    assert!(r.alerts.iter().any(told), "{:?}", r.alerts);
    assert!(copies.iter().all(|c| w.whole(c)));
    w.reader.down.clear();
    w.quiet(1).await;
    let r = w.report();
    let newest = &copies.last().unwrap().name;
    assert!(r.verdicts.iter().any(|v| v.copy == *newest));
    assert!(r.verdicts.iter().all(|v| v.good));
}

/// Rule 2: a disk's record this keeper doesn't understand, as one that also names parts would
/// be, stops all deletion: nobody else's copy goes, nor any file it alone may name.
#[tokio::test]
async fn a_disk_record_from_later_stops_all_deletion() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let old = w.database(db, "good 1").await;
    w.keep().await;
    w.tick(DAY);
    w.database(db, "good 2").await;
    let main = w.file("good", FileRole::Main).await;
    let blocks = w.file("changed blocks", FileRole::Part).await;
    let named = (names::object(&blocks.id), blocks.version_id.clone());
    let later = CopyRecord::new(ItemId::random(), ItemKind::Disk, w.now, vec![main, blocks]);
    let json = serde_json::to_vec(&later).unwrap();
    let to = w.setup.identity.to_public();
    let sealed = jkbase_seal::envelope::seal(&[&to], &json).unwrap();
    let name = names::new_record();
    let version = w.provider.lock().put("nightly", &name, sealed, false);
    let done = w.quiet(45).await;
    assert!(matches!(done.report.deletion, Deletion::Blocked(_)));
    assert!(w.there(&old) && w.provider.lock().deleted.is_empty());
    assert!(w.provider.lock().has(&named.0, &named.1));
    // Only a person can say that it is worthless.
    w.setup.discard.insert(crate::view::at(&name, &version));
    w.quiet(1).await;
    assert!(!w.there(&old));
}
