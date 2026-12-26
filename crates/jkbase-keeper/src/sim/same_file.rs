//! Two copies of one disk that name one stored file: an app that slept through the night is recorded
//! again, and nothing is sent (docs/disk-backups-design.md).

use super::*;

/// A record of `item`'s disk naming `main`.
async fn copy_of(w: &mut World, item: ItemId, main: &FileRef, opens: bool) -> Sent {
    let r = CopyRecord::new(item, ItemKind::Disk, w.now, vec![main.clone()]);
    w.record(&r, &[], opens).await
}

fn is_stored(w: &World, main: &FileRef) -> bool {
    let s = w.provider.lock();
    s.has(&names::object(&main.id), &main.version_id)
}

/// Run daily until `c` is gone; how many days that took.
async fn until_gone(w: &mut World, c: &Sent) -> u64 {
    for day in 1..=70 {
        w.quiet(1).await;
        if !w.there(c) {
            return day;
        }
    }
    panic!("{} stays", c.name.record);
}

/// The file outlives the record it was sent with for as long as another names it, and goes with that.
/// Each was the last good copy until the next, so its 30 days began anew meanwhile.
#[tokio::test]
async fn a_file_stays_for_the_last_copy_that_names_it() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    let main = w.file("good 1", FileRole::Main).await;
    let first = copy_of(&mut w, disk, &main, true).await;
    w.keep().await;
    w.quiet(19).await;
    w.tick(DAY);
    let again = copy_of(&mut w, disk, &main, true).await;
    w.keep().await;
    w.quiet(15).await;
    let other = w.file("good 2", FileRole::Main).await;
    let newer = copy_of(&mut w, disk, &other, true).await;
    until_gone(&mut w, &first).await;
    assert!(w.whole(&again) && is_stored(&w, &main));
    let apart = until_gone(&mut w, &again).await;
    assert!(apart > 5, "gone {apart} days after the first");
    // The file may go a run later than its last record.
    w.quiet(2).await;
    assert!(!is_stored(&w, &main));
    assert!(w.whole(&newer));
}

/// Bad for one is bad for both, or the older would pass for the last good copy.
#[tokio::test]
async fn a_bad_file_makes_every_copy_that_names_it_bad() {
    let mut w = World::new().await;
    let disk = ItemId::random();
    let main = w.file("bad", FileRole::Main).await;
    let first = copy_of(&mut w, disk, &main, false).await;
    w.tick(DAY);
    let again = copy_of(&mut w, disk, &main, false).await;
    let mut verdicts = std::collections::BTreeMap::new();
    for _ in 0..10 {
        for v in w.quiet(1).await.report.verdicts {
            verdicts.insert(v.copy.record.clone(), v.good);
        }
    }
    for c in [first, again] {
        assert_eq!(verdicts.get(&c.name.record), Some(&false));
    }
}
