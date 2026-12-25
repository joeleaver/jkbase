use super::*;
use crate::hibernate::{Why, hibernate_project};
use crate::mail_vm::unproven_tests::Disk;
use crate::teardown::handle_teardown;
use stand_in::{Makes, USED, Vm};
use std::sync::atomic::Ordering::SeqCst;

#[path = "sleeps_stand_in.rs"]
mod stand_in;

const SOON: Duration = Duration::from_secs(8);

/// However slow the disk, a visitor has the app back at once, as it was.
#[tokio::test]
async fn a_visitor_ends_a_slow_sleep() {
    let vm = Vm::running("sleeps-visit", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    let ip = timeout(SOON, vm.visit()).await.expect("at once").unwrap();
    assert_eq!(ip, vm.ip);
    sleep.await.unwrap().unwrap();
    vm.assert_goes_on().await;
}

#[tokio::test]
async fn an_undisturbed_sleep_leaves_a_whole_snapshot_and_no_vm() {
    let vm = Vm::running("sleeps-whole", Makes::Small).await;
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_stopped().await;
    assert!(!vm.resumed());
    let plat = vm.platform.lock().await;
    assert!(plat.sleeps.going.is_empty());
    let meta = plat.store.get_snapshot_meta(vm.id).unwrap().unwrap();
    assert_eq!(std::fs::read(&meta.snapshot_path).unwrap(), b"s");
    let mem = std::fs::read(&meta.mem_file_path).unwrap();
    assert_eq!(mem.len(), 8 << 20);
    let used = (0..).zip(mem).filter(|(_, b)| *b != 0).map(|(at, _)| at);
    assert_eq!(used.collect::<Vec<u64>>(), USED);
}

/// A mail VM's disk is written out before it is let go, with the platform free for everybody else.
/// If that hangs there is no sleep, and the disk stays held.
#[tokio::test]
async fn a_mail_vm_sleeps_once_its_disk_is_written_out() {
    for (id, stuck) in [("sleeps-pin.mail", false), ("sleeps-stuck.mail", true)] {
        let vm = Vm::running(id, Makes::Small).await;
        let disk = Arc::new(Disk::default());
        disk.pinned.lock().unwrap().insert(id.into());
        disk.pages.store(3000, SeqCst);
        disk.stuck.store(stuck, SeqCst);
        vm.platform.lock().await.data_disk = disk.clone();
        let sleep = vm.sleep(true);
        while vm.alive() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let free = timeout(Duration::from_millis(1500), vm.state()).await;
        assert_eq!(free.expect("locked"), Some(VmLifecycle::Hibernating));
        sleep.await.unwrap().unwrap();
        let plat = vm.platform.lock().await;
        let asleep = plat.store.get_snapshot_meta(id).unwrap().is_some();
        let held = plat.disk_tokens.contains_key(id);
        assert_eq!((asleep, held), (!stuck, stuck), "{id}");
        assert_eq!(disk.detached(), u32::from(!stuck), "{id}");
    }
}

/// A full disk, say. The app did nothing wrong.
#[tokio::test]
async fn a_failed_snapshot_leaves_an_idle_vm_running() {
    let vm = Vm::running("sleeps-fails", Makes::Fails).await;
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_goes_on().await;
}

/// A connection that came after the idle loop looked, such as a silent mail session.
#[tokio::test]
async fn a_vm_that_something_live_holds_doesnt_go_to_sleep() {
    let vm = Vm::running("sleeps-held", Makes::Small).await;
    let (p, r, s) = (vm.platform.clone(), vm.routing.clone(), vm.shipper.clone());
    let held = |id: &str| id == vm.id;
    let why = Why::Idle { held: &held };
    hibernate_project(vm.id, p, r, s, why).await.unwrap();
    vm.assert_goes_on().await;
    assert_eq!(vm.asked("PATCH /vm "), 0);
}

/// It is `Running` before it answers. Its database's VM goes by the project's name too.
#[tokio::test]
async fn a_vm_being_deployed_doesnt_go_to_sleep() {
    for (id, project) in [
        ("sleeps-deploy", "sleeps-deploy"),
        ("sleeps-dep.db", "sleeps-dep"),
    ] {
        let vm = Vm::running(id, Makes::Small).await;
        let deploy = vm.platform.lock().await.deploying.begin(project);
        vm.sleep(false).await.unwrap().unwrap();
        vm.assert_goes_on().await;
        assert_eq!(vm.asked("PATCH /vm "), 0);
        drop(deploy);
        vm.sleep(false).await.unwrap().unwrap();
        vm.assert_stopped().await;
    }
}

#[tokio::test]
async fn a_vm_that_must_stop_stops_without_a_snapshot_too() {
    let vm = Vm::running("sleeps-must", Makes::Fails).await;
    vm.sleep(true).await.unwrap().unwrap();
    vm.assert_stopped().await;
    assert!(!vm.resumed());
}

/// Nobody can call off the sleep of a VM that must stop.
#[tokio::test]
async fn a_vm_that_must_stop_has_no_say() {
    let vm = Vm::running("sleeps-quota", Makes::Endless).await;
    let sleep = vm.sleep(true);
    vm.copying().await;
    vm.platform.lock().await.sleeps.call_off(vm.id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(vm.state().await, Some(VmLifecycle::Hibernating));
    assert!(!vm.resumed());
    sleep.abort();
}

/// Over quota while it falls asleep: neither a visitor nor a failure brings it back.
#[tokio::test]
async fn an_idle_vm_that_must_stop_by_now_doesnt_run_on() {
    let vm = Vm::running("sleeps-late", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    vm.sleep(true).await.unwrap().unwrap();
    vm.platform.lock().await.sleeps.call_off(vm.id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(vm.state().await, Some(VmLifecycle::Hibernating));
    // As if its copy had failed.
    vm.platform.lock().await.sleeps.going[vm.id]
        .calls
        .off
        .cancel();
    sleep.await.unwrap().unwrap();
    vm.assert_stopped().await;
    assert!(!vm.resumed());
}

/// And its slow copy doesn't lock out a deploy or a deletion for long.
#[tokio::test]
async fn an_idle_vm_that_must_stop_by_now_doesnt_copy_on() {
    let vm = Vm::running("sleeps-soon", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    vm.sleep(true).await.unwrap().unwrap();
    timeout(GRACE * 3, sleep)
        .await
        .expect("soon")
        .unwrap()
        .unwrap();
    vm.assert_stopped().await;
    assert!(!vm.resumed());
    let plat = vm.platform.lock().await;
    assert!(plat.store.get_snapshot_meta(vm.id).unwrap().is_none());
}

/// Its disk may already be another VM's: it must never write to it again.
#[tokio::test]
async fn a_superseded_vm_is_never_resumed() {
    let vm = Vm::running("sleeps-old", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    {
        let mut plat = vm.platform.lock().await;
        plat.vm_incarnations.retire(vm.id);
        plat.sleeps.call_off(vm.id);
    }
    sleep.await.unwrap().unwrap();
    assert!(!vm.resumed() && !vm.alive());
    assert_eq!(vm.state().await, Some(VmLifecycle::Hibernated));
    assert!(!vm.platform.lock().await.vms.contains_key(vm.id));
}

#[tokio::test]
async fn deleting_a_project_doesnt_wait_for_its_sleep() {
    let vm = Vm::running("sleeps-gone", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    let gone = vm.platform.lock().await.store.delete_project(vm.id);
    gone.unwrap();
    // It fails to remove the network device that there isn't.
    let _ = timeout(SOON, handle_teardown(vm.id, &vm.platform))
        .await
        .expect("at once");
    sleep.await.unwrap().unwrap();
    assert!(!vm.alive());
    assert_eq!(vm.state().await, None);
    let routes = vm.routing.read().await;
    assert!(routes.is_empty(), "its address is free again: {routes:?}");
}

/// Up again and re-adoptable before the server exits, and nobody goes to sleep after that.
#[tokio::test]
async fn the_servers_end_wakes_who_is_falling_asleep() {
    let vm = Vm::running("sleeps-end", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    end_all(&vm.platform).await;
    vm.assert_goes_on().await;
    sleep.await.unwrap().unwrap();
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_goes_on().await;
}

/// Such as a full disk: the VM sleeps the next time, with a snapshot.
#[tokio::test]
async fn a_vm_sleeps_after_a_snapshot_that_failed() {
    let vm = Vm::running("sleeps-again", Makes::FailsOnce).await;
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_goes_on().await;
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_stopped().await;
    let plat = vm.platform.lock().await;
    assert!(plat.store.get_snapshot_meta(vm.id).unwrap().is_some());
}

/// A CPU that answers too late is no reason to kill the VM, nor to leave it half stopped, whether it
/// was told to pause, to save its state or to go on. Firecracker can't snapshot the VM after that, so
/// the next sleep is without one, its files written out, and doesn't try.
#[tokio::test]
async fn a_late_cpu_costs_a_vm_its_snapshots_only() {
    for (id, late) in [
        ("sleeps-cpu-00", (0, 0)),
        ("sleeps-cpu-20", (2, 0)),
        ("sleeps-cpu-30", (3, 0)),
        ("sleeps-cpu-01", (0, 1)),
        ("sleeps-cpu-31", (3, 1)),
        ("sleeps-cpu-02", (0, 2)),
        ("sleeps-cpu-32", (3, 2)),
    ] {
        // There is a resume to be late for only after a failure. Else a snapshot would work out, so
        // that it shows if one is taken.
        let makes = if late.1 == 2 {
            Makes::FailsOnce
        } else {
            Makes::Small
        };
        let vm = Vm::with_late_cpu(id, makes, Some(late)).await;
        vm.sleep(false).await.unwrap().unwrap();
        vm.assert_goes_on().await;

        // A server that doesn't know finds out, at no more cost than that.
        vm.adopt_anew().await;
        vm.sleep(false).await.unwrap().unwrap();
        vm.assert_goes_on().await;
        assert_eq!(vm.asked("PATCH /vm HTTP/1.1 Paused"), 2);
        assert_eq!(vm.asked("GET /_jkbase/sync"), 0);

        vm.sleep(false).await.unwrap().unwrap();
        vm.assert_stopped().await;
        assert_eq!(vm.asked("PATCH /vm HTTP/1.1 Paused"), 2);
        assert_eq!(vm.asked("GET /_jkbase/sync"), 1);
        let plat = vm.platform.lock().await;
        assert!(plat.store.get_snapshot_meta(id).unwrap().is_none());
    }
}

#[tokio::test]
async fn a_visitor_has_a_vm_back_that_was_to_stop_without_a_snapshot() {
    let vm = Vm::with_late_cpu("sleeps-sync", Makes::SyncHangs, Some((0, 0))).await;
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_goes_on().await;
    let sleep = vm.sleep(false);
    vm.asked_for("GET /_jkbase/sync").await;
    let ip = timeout(SOON, vm.visit()).await.expect("at once").unwrap();
    assert_eq!(ip, vm.ip);
    sleep.await.unwrap().unwrap();
    vm.assert_goes_on().await;
}

/// Firecracker does the guest's I/O on the thread that answers, so a pause may take long. If it gets
/// there while a visitor waits, they have the VM back, without the snapshot first.
#[tokio::test]
async fn a_visitor_during_a_slow_pause_has_the_vm_back() {
    let vm = Vm::running("sleeps-pause", Makes::PauseWaits).await;
    let sleep = vm.sleep(false);
    vm.asked_for("PATCH /vm ").await;
    let wanted = async {
        while !vm.platform.lock().await.sleeps.going[vm.id]
            .calls
            .off
            .is_cancelled()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        vm.let_pause();
    };
    let (ip, ()) = timeout(SOON, async { tokio::join!(vm.visit(), wanted) })
        .await
        .expect("at once");
    assert_eq!(ip.unwrap(), vm.ip);
    sleep.await.unwrap().unwrap();
    assert_eq!(vm.asked("PUT /snapshot/create"), 0);
    vm.assert_goes_on().await;
}

/// Firecracker can't be interrupted. Who waits for one that doesn't answer, a visitor or a quota,
/// gets the VM's end instead of one error after another, whatever it was asked.
#[tokio::test]
async fn nobody_waits_long_for_a_firecracker_that_doesnt_answer() {
    let cases = [
        ("sleeps-busy-pv", Makes::PauseWaits, true, false),
        ("sleeps-busy-pq", Makes::PauseWaits, true, true),
        ("sleeps-busy-sv", Makes::Hangs, true, false),
        ("sleeps-busy-sq", Makes::Hangs, true, true),
        ("sleeps-busy-dv", Makes::Hangs, false, false),
        ("sleeps-busy-dq", Makes::Hangs, false, true),
    ];
    let all = cases.map(|(id, makes, room, must_stop)| async move {
        let vm = Vm::running(id, makes).await;
        vm.platform.lock().await.sleeps.room_in_test = Some(room);
        let sleep = vm.sleep(false);
        vm.asked_for(match makes {
            Makes::Hangs => "PUT /snapshot/create",
            _ => "PATCH /vm ",
        })
        .await;
        // Alone, it has all the time it needs.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(vm.alive() && !sleep.is_finished());
        if must_stop {
            vm.sleep(true).await.unwrap().unwrap();
        } else {
            vm.platform.lock().await.sleeps.call_off(id);
        }
        let ended = timeout(SOON, sleep).await;
        ended
            .unwrap_or_else(|_| panic!("{id}: no end"))
            .unwrap()
            .unwrap();
        vm.assert_stopped().await;
        assert!(!vm.resumed());
    });
    futures_util::future::join_all(all).await;
}

/// The same for a resume, which nobody else on the host has to wait for.
#[tokio::test]
async fn a_resume_that_isnt_answered_holds_nobody_up() {
    let vm = Vm::running("sleeps-stuck", Makes::ResumeHangs).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    vm.platform.lock().await.sleeps.call_off(vm.id);
    while !vm.resumed() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let lock = timeout(GRACE / 2, vm.platform.lock()).await;
    drop(lock.expect("the platform is free"));
    assert!(!sleep.is_finished());
    timeout(SOON, sleep)
        .await
        .expect("an end")
        .unwrap()
        .unwrap();
    vm.assert_stopped().await;
}

/// The VM must be able to sleep if its memory can't be read in, only not so well.
#[tokio::test]
async fn memory_is_read_in_or_done_without() {
    let vm = Vm::running("sleeps-read", Makes::Small).await;
    assert!(ready_to_sleep(&vm.platform, vm.id).await);
    assert!(ready_to_sleep(&vm.platform, "sleeps-nobody").await);
}
