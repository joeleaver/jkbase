//! Sleeps of a VM whose disk is being copied, called off or failed at each step: whatever ran past the
//! switch to the copier's loop, the copy is void and its view gone BEFORE the VM is told to go on.

use super::stand_in::{Copy, Makes, Vm};
use super::*;

/// A sleep up to and with its snapshot.
const TO_SNAPSHOT: [&str; 5] = [
    "pause",
    "leave",
    "on its way to loop B",
    "switch",
    "snapshot",
];
/// The way back after the switch.
const BACK: [&str; 3] = ["void", "view gone", "resume"];

async fn copied(id: &'static str, makes: Makes, how: Copy) -> Vm {
    let vm = Vm::running(id, makes).await;
    vm.copied(how).await;
    vm
}

/// The snapshot names the loop, and the copy reads on once the VM is dead.
#[tokio::test]
async fn an_undisturbed_sleep_switches_before_its_snapshot() {
    let vm = copied("dsleep-whole", Makes::Small, Copy::Lets).await;
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_stopped().await;
    assert_eq!(vm.steps(), [&TO_SNAPSHOT[..], &["VM dead"]].concat());
}

#[tokio::test]
async fn called_off_before_the_pause_the_copy_goes_on() {
    let vm = copied("dsleep-pause", Makes::PauseWaits, Copy::Lets).await;
    let sleep = vm.sleep(false);
    vm.asked_for("PATCH /vm ").await;
    vm.platform.lock().await.sleeps.call_off(vm.id);
    vm.let_pause();
    assert!(sleep.await.unwrap());
    vm.assert_goes_on().await;
    assert_eq!(vm.steps(), ["pause", "resume"]);
}

/// The visitor doesn't wait for the pages to be written down either.
#[tokio::test]
async fn called_off_while_it_leaves_the_live_device_the_copy_goes_on() {
    let vm = copied("dsleep-leave", Makes::Small, Copy::HoldsOn).await;
    let sleep = vm.sleep(false);
    vm.asked_for("COPY leave").await;
    timeout(SOON, vm.visit()).await.expect("at once").unwrap();
    assert!(sleep.await.unwrap());
    vm.assert_goes_on().await;
    assert_eq!(vm.steps(), ["pause", "leave", "resume"]);
}

/// Nobody waits for the VM, but it isn't left paused for as long as a disk hangs.
#[tokio::test]
async fn a_disk_too_slow_to_leave_keeps_an_idle_vm_awake_and_stops_one_that_must() {
    let vm = copied("dsleep-slow", Makes::Small, Copy::HoldsOn).await;
    let slept = timeout(SOON, vm.sleep(false)).await;
    assert!(slept.expect("its own limit").unwrap());
    vm.assert_goes_on().await;
    assert_eq!(vm.steps(), ["pause", "leave", "resume"]);
    let stopped = timeout(SOON, vm.sleep(true)).await;
    assert!(stopped.expect("its own limit").unwrap());
    vm.assert_stopped().await;
    assert_eq!(vm.steps()[3..], ["pause", "leave", "VM dead"]);
}

#[tokio::test]
async fn called_off_after_the_switch_the_copy_ends_first() {
    let vm = copied("dsleep-switch", Makes::SwitchWaits, Copy::Lets).await;
    let sleep = vm.sleep(false);
    vm.asked_for("PATCH /drives/data").await;
    vm.platform.lock().await.sleeps.call_off(vm.id);
    vm.let_go_on();
    assert!(sleep.await.unwrap());
    vm.assert_goes_on().await;
    assert_eq!(vm.steps(), [&TO_SNAPSHOT[..4], &BACK].concat());
}

#[tokio::test]
async fn called_off_while_its_snapshot_is_written_the_copy_ends_first() {
    let vm = copied("dsleep-copy", Makes::Endless, Copy::Lets).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    timeout(SOON, vm.visit()).await.expect("at once").unwrap();
    assert!(sleep.await.unwrap());
    vm.assert_goes_on().await;
    assert_eq!(vm.steps(), [&TO_SNAPSHOT[..], &BACK].concat());
}

#[tokio::test]
async fn a_failed_snapshot_ends_the_copy_before_the_vm_runs_on() {
    let vm = copied("dsleep-fails", Makes::Fails, Copy::Lets).await;
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_goes_on().await;
    assert_eq!(vm.steps(), [&TO_SNAPSHOT[..], &BACK].concat());
}

/// Nobody knows which device the VM is on.
#[tokio::test]
async fn a_switch_without_an_answer_counts_as_one() {
    let vm = copied("dsleep-lost", Makes::SwitchLost, Copy::Lets).await;
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_goes_on().await;
    assert_eq!(vm.steps(), [&TO_SNAPSHOT[..4], &BACK].concat());
}

/// A resume would queue behind the switch, so there is none, nor a word to the copy before the end.
#[tokio::test]
async fn a_switch_that_hangs_ends_the_vm_once_somebody_waits() {
    let vm = copied("dsleep-hangs", Makes::SwitchWaits, Copy::Lets).await;
    let sleep = vm.sleep(false);
    vm.asked_for("PATCH /drives/data").await;
    vm.platform.lock().await.sleeps.call_off(vm.id);
    skip(MOST_GRACE).await;
    assert!(timeout(GRACE * 3, sleep).await.expect("soon").unwrap());
    vm.assert_stopped().await;
    assert_eq!(vm.steps(), [&TO_SNAPSHOT[..4], &["VM dead"]].concat());
}

#[tokio::test]
async fn a_vm_whose_view_stays_is_killed_not_resumed() {
    let vm = copied("dsleep-view", Makes::Fails, Copy::ViewStays).await;
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_stopped().await;
    assert_eq!(
        vm.steps(),
        [&TO_SNAPSHOT[..], &["void", "VM dead"]].concat()
    );
}

/// Its guest is owed a write error, which it hears at its last sync; on another device it never would.
#[tokio::test]
async fn a_vm_that_cant_leave_the_live_device_is_synced_and_stopped() {
    let vm = copied("dsleep-stuck", Makes::Small, Copy::Stuck).await;
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_stopped().await;
    assert_eq!(vm.steps(), ["VM dead"]);
    assert_eq!(vm.asked("GET /_jkbase/sync"), 1);
}
