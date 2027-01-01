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
        vm.platform.lock().await.sleeps.rooms.in_test = Some(false);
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

/// How an idle sleep of `vm` ended; `used`: somebody uses the VM once the flush has begun.
async fn falls_asleep(vm: &Vm, used: bool) -> bool {
    let (p, r, s) = (&vm.platform, &vm.routing, &vm.shipper);
    let before = vm.asked("GET /_jkbase/sync");
    let held = |_: &str| used && vm.asked("GET /_jkbase/sync") > before;
    assert!(hibernate_if_free(vm.id, p, r, s, Why::Idle { held: &held }).await);
    vm.state().await == Some(VmLifecycle::Hibernated)
}

/// The agent never says that all is written out: three times the VM stays up for it, then it sleeps. What
/// only its RAM held is in the snapshot, which says so, and one of the earlier kind leaves none.
#[tokio::test]
async fn an_unconfirmed_flush_puts_an_idle_sleep_off_three_times() {
    for (id, earlier) in [("sleeps-tries", false), ("sleeps-tries-e", true)] {
        let vm = Vm::running(id, Makes::Small).await;
        vm.platform.lock().await.sleeps.earlier_in_test = Some(earlier);
        vm.refuse_syncs(true);
        for _ in 0..2 {
            assert!(!falls_asleep(&vm, false).await, "{id}");
        }
        // A confirmed one, of a sleep that was called off for another reason, starts the count over.
        vm.refuse_syncs(false);
        if earlier {
            assert!(!falls_asleep(&vm, true).await, "in use again");
            vm.refuse_syncs(true);
            assert!(!falls_asleep(&vm, false).await);
            assert!(!falls_asleep(&vm, false).await);
        }
        vm.refuse_syncs(true);
        assert!(!falls_asleep(&vm, false).await, "{id}");
        vm.assert_goes_on().await;
        // The time of one that is used has run out too, but it isn't idle.
        if earlier {
            assert!(!falls_asleep(&vm, true).await, "in use");
        }
        assert!(falls_asleep(&vm, false).await, "{id}");
        vm.assert_stopped().await;
        let left = vm.platform.lock().await.store.get_snapshot_meta(id);
        let unconfirmed = left.unwrap().map(|s| s.unconfirmed);
        assert_eq!(unconfirmed, (!earlier).then_some(true), "{id}");
    }
}

/// Nobody is there to try again.
#[tokio::test]
async fn one_that_must_stop_is_asked_once() {
    for (id, earlier) in [("sleeps-once", false), ("sleeps-once.db", true)] {
        let vm = Vm::running(id, Makes::Small).await;
        vm.platform.lock().await.sleeps.earlier_in_test = Some(earlier);
        vm.refuse_syncs(true);
        assert!(vm.sleep(true).await.unwrap());
        vm.assert_stopped().await;
        assert_eq!(vm.asked("GET /_jkbase/sync"), 1, "{id}");
        let left = vm.platform.lock().await.store.get_snapshot_meta(id);
        assert_eq!(left.unwrap().is_some(), !earlier, "{id}");
    }
}

/// It isn't even asked, and only one of the earlier kind is held back.
#[tokio::test]
async fn a_deferral_and_the_first_hour_hold_back_the_idle_stop() {
    let vm = Vm::running("sleeps-defer", Makes::Small).await;
    let now = jkbase_control::auth::timestamp();
    {
        let mut plat = vm.platform.lock().await;
        plat.sleeps.earlier_in_test = Some(true);
        plat.earlier_since = Some(now);
    }
    assert!(!falls_asleep(&vm, false).await, "the first hour");
    {
        let mut plat = vm.platform.lock().await;
        plat.earlier_since = Some(0);
        let set = plat.store.set_earlier_deferral(vm.id, now + 600, now);
        set.unwrap();
    }
    assert!(!falls_asleep(&vm, false).await, "deferred");
    vm.assert_goes_on().await;
    assert_eq!(vm.asked("GET /_jkbase/sync"), 0);
    vm.platform.lock().await.sleeps.earlier_in_test = Some(false);
    assert!(falls_asleep(&vm, false).await);
}
