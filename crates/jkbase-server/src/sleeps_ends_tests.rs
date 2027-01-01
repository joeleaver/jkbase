//! With what a VM's sleep ends: a whole snapshot, one that may miss something, or none.

use super::*;

/// On a host without the RAM, Firecracker writes the snapshot itself, and it can change the files until
/// it is dead. What isn't as long as a whole one is none: the next start is a cold one.
#[tokio::test]
async fn a_snapshot_straight_to_the_disk_is_kept_only_if_it_is_whole() {
    for (id, makes, kept) in [
        ("sleeps-disk", Makes::Small, true),
        ("sleeps-disk.db", Makes::Small, true),
        ("sleeps-short", Makes::CutShort, false),
    ] {
        let vm = Vm::running(id, makes).await;
        vm.platform.lock().await.sleeps.room_in_test = Some(false);
        assert!(vm.sleep(false).await.unwrap());
        vm.assert_stopped().await;
        let plat = vm.platform.lock().await;
        let asleep = plat.store.get_snapshot_meta(id).unwrap().is_some();
        assert_eq!(
            (asleep, vm.snapshots().len()),
            (kept, usize::from(kept)),
            "{id}"
        );
    }
}
