use super::*;
use crate::disk_moves::MOVING;
use crate::hibernate::{Why, hibernate_if_free, hibernate_project};
use crate::mail_vm::unproven_tests::Disk;
use crate::self_fence::{Fenced, self_fence_project};
use crate::vm_lock::lock_vm;
use crate::vm_ops::{deploy, drop_dedicated_db, teardown};
use crate::vm_test_host::{make_unbootable, skip, until};
use jkbase_control::api::{DbDropOutcome, DeployCommit};
use stand_in::{Makes, USED, Vm};
use std::cell::Cell;
use std::sync::atomic::Ordering::SeqCst;

#[path = "sleeps_stand_in.rs"]
mod stand_in;

#[path = "disk_sleep_tests.rs"]
mod copied_disk;

#[path = "sleeps_ends_tests.rs"]
mod ends;

const SOON: Duration = Duration::from_secs(8);
/// To [`skip`] once somebody waits. The kill that follows is a real one, by the real clock.
const MOST_GRACE: Duration = GRACE.saturating_sub(Duration::from_millis(100));

/// Whose snapshot is being written, by [`Writing`].
async fn writing(vm: &Vm) -> (Writing, Vec<String>) {
    let all = vm.platform.lock().await.sleeps.writing.clone();
    let now = all.now();
    (all, now)
}

/// Until nobody writes: the thread may take a moment to hear that it is to stop.
async fn nobody_writes(all: &Writing) {
    let began = Instant::now();
    while !all.now().is_empty() {
        assert!(began.elapsed() < SOON, "{:?} stay", all.now());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Whether it can be called off or not, and however it ends.
#[tokio::test]
async fn an_id_is_among_the_writers_while_its_snapshot_is_written() {
    for (id, must) in [("sleeps-wr-idle", false), ("sleeps-wr-must", true)] {
        let vm = Vm::running(id, Makes::Endless).await;
        assert!(writing(&vm).await.1.is_empty());
        let sleep = vm.sleep(must);
        vm.copying().await;
        let (all, now) = writing(&vm).await;
        assert_eq!(now, [id]);
        if must {
            // As a panic does: its future goes, and the thread is told.
            sleep.abort();
            assert!(sleep.await.is_err());
        } else {
            vm.visit().await.unwrap();
            assert!(sleep.await.unwrap());
        }
        nobody_writes(&all).await;
        // The thread removes what it wrote, here nobody else: so it was done.
        assert!(!must || vm.snapshots().is_empty(), "it still writes");
    }
    for (id, makes, must) in [
        ("sleeps-wr-whole", Makes::Small, false),
        ("sleeps-wr-fails", Makes::Fails, false),
        ("sleeps-wr-stop", Makes::Fails, true),
    ] {
        let vm = Vm::running(id, makes).await;
        assert!(vm.sleep(must).await.unwrap());
        assert!(writing(&vm).await.1.is_empty(), "{id}");
    }
}

/// Nobody waits any more for a Firecracker that hangs in its snapshot or at the VM's way back, but until
/// it is dead it may write.
#[tokio::test]
async fn a_firecracker_that_is_given_up_counts_as_a_writer_until_it_is_dead() {
    for (id, makes) in [
        ("sleeps-wr-hangs", Makes::Hangs),
        ("sleeps-wr-up", Makes::ResumeHangs),
    ] {
        let vm = Vm::running(id, makes).await;
        let (all, _) = writing(&vm).await;
        let sleep = vm.sleep(false);
        match makes {
            Makes::Hangs => vm.asked_for("PUT /snapshot/create").await,
            _ => vm.copying().await,
        }
        assert_eq!(all.now(), [id]);
        vm.platform.lock().await.sleeps.call_off(id);
        if makes == Makes::ResumeHangs {
            until("told to go on", async || vm.resumed()).await;
        }
        skip(MOST_GRACE).await;
        while vm.alive() {
            // Asked first: it may die in between.
            let now = all.now();
            assert!(!now.is_empty() || !vm.alive(), "{id}: out before its death");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(sleep.await.unwrap());
        assert!(all.now().is_empty());
    }
}

/// The thread of a sleep that was called off holds its own, and the next sleep of the VM another.
#[test]
fn the_last_writer_takes_the_id_out() {
    let all = Writing::default();
    let (hibernation, other) = (all.begin("a"), all.begin("b"));
    let thread = hibernation.clone();
    drop((hibernation, other));
    assert_eq!(all.now(), ["a"]);
    let next = all.begin("a");
    drop(thread);
    assert_eq!(all.now(), ["a"]);
    let panicked = std::thread::spawn(move || {
        let _next = next;
        panic!("on purpose");
    });
    assert!(panicked.join().is_err());
    assert!(all.now().is_empty());
}

/// However slow the disk, a visitor has the app back at once, as it was.
#[tokio::test]
async fn a_visitor_ends_a_slow_sleep() {
    let vm = Vm::running("sleeps-visit", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    let ip = timeout(SOON, vm.visit()).await.expect("at once").unwrap();
    assert_eq!(ip, vm.ip);
    assert!(sleep.await.unwrap());
    vm.assert_goes_on().await;
}

#[tokio::test]
async fn an_undisturbed_sleep_leaves_a_whole_snapshot_and_no_vm() {
    let vm = Vm::running("sleeps-whole", Makes::Small).await;
    let ran = vm_rootfs(&vm).await;
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_stopped().await;
    assert!(!vm.resumed());
    let plat = vm.platform.lock().await;
    assert!(plat.sleeps.going.is_empty());
    let meta = plat.store.get_snapshot_meta(vm.id).unwrap().unwrap();
    assert_eq!(meta.rootfs_hash_v2, Some(ran));
    assert_eq!(meta.base_rootfs_hash, None);
    assert_eq!(std::fs::read(&meta.snapshot_path).unwrap(), b"s");
    let mem = std::fs::read(&meta.mem_file_path).unwrap();
    assert_eq!(mem.len(), 8 << 20);
    let used = (0..).zip(mem).filter(|(_, b)| *b != 0).map(|(at, _)| at);
    assert_eq!(used.collect::<Vec<u64>>(), USED);
}

/// The rootfs `vm` is said to run on.
async fn vm_rootfs(vm: &Vm) -> String {
    let hash = "a".repeat(64);
    let mut plat = vm.platform.lock().await;
    plat.vm_rootfs_hashes.insert(vm.id.into(), hash.clone());
    hash
}

/// Its files are written out, it is stopped, and the next start is a cold one.
#[tokio::test]
async fn a_vm_of_an_earlier_start_is_flushed_and_leaves_no_snapshot() {
    for (id, must_stop) in [("sleeps-earlier", false), ("sleeps-earlier.db", true)] {
        let vm = Vm::running(id, Makes::Small).await;
        vm.platform.lock().await.sleeps.earlier_in_test = None;
        assert!(vm.sleep(must_stop).await.unwrap());
        vm.assert_stopped().await;
        assert_eq!(vm.asked("GET /_jkbase/sync"), 1, "{id}");
        assert_eq!(vm.asked("PUT /snapshot/create"), 0, "{id}");
        let plat = vm.platform.lock().await;
        assert!(plat.store.get_snapshot_meta(id).unwrap().is_none(), "{id}");
    }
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
        until("writing out", async || disk.closing.load(SeqCst) == 1).await;
        let free = timeout(Duration::from_millis(1500), vm.state()).await;
        assert_eq!(free.expect("locked"), Some(VmLifecycle::Hibernating));
        // The end of the stuck one tries again, which needn't take as long.
        disk.pages.store(0, SeqCst);
        skip(Duration::from_millis(2900)).await;
        assert!(sleep.await.unwrap(), "{id}: not begun");
        let plat = vm.platform.lock().await;
        let asleep = plat.store.get_snapshot_meta(id).unwrap().is_some();
        let held = plat.disk_tokens.contains_key(id);
        assert_eq!((asleep, held), (!stuck, stuck), "{id}");
        assert_eq!(disk.detached(), u32::from(!stuck), "{id}");
    }
}

/// A mail VM whose server isn't up is stopped without a snapshot, once its agent has written out.
#[tokio::test]
async fn a_mail_vm_that_isnt_ready_is_stopped_without_a_snapshot() {
    let vm = Vm::running("sleeps-unready.mail", Makes::NotReady).await;
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_stopped().await;
    assert_eq!(vm.asked("GET /_jkbase/sync"), 1);
    assert_eq!(vm.asked("PUT /snapshot/create"), 0);
    let plat = vm.platform.lock().await;
    assert!(plat.store.get_snapshot_meta(vm.id).unwrap().is_none());
}

/// A full disk, say. The app did nothing wrong.
#[tokio::test]
async fn a_failed_snapshot_leaves_an_idle_vm_running() {
    let vm = Vm::running("sleeps-fails", Makes::Fails).await;
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_goes_on().await;
}

/// A connection that came after the idle loop looked, such as a silent mail session.
#[tokio::test]
async fn a_vm_that_something_live_holds_doesnt_go_to_sleep() {
    let vm = Vm::running("sleeps-held", Makes::Small).await;
    let held = |id: &str| id == vm.id;
    let why = Why::Idle { held: &held };
    assert!(hibernate_if_free(vm.id, &vm.platform, &vm.routing, &vm.shipper, why).await);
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
        assert!(vm.sleep(false).await.unwrap());
        vm.assert_goes_on().await;
        assert_eq!(vm.asked("PATCH /vm "), 0);
        drop(deploy);
        assert!(vm.sleep(false).await.unwrap());
        vm.assert_stopped().await;
    }
}

#[tokio::test]
async fn a_vm_that_must_stop_stops_without_a_snapshot_too() {
    let vm = Vm::running("sleeps-must", Makes::Fails).await;
    assert!(vm.sleep(true).await.unwrap());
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
    assert!(vm.sleep(true).await.unwrap());
    vm.platform.lock().await.sleeps.call_off(vm.id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(vm.state().await, Some(VmLifecycle::Hibernating));
    // As if its copy had failed.
    vm.platform.lock().await.sleeps.going[vm.id]
        .calls
        .off
        .cancel();
    assert!(sleep.await.unwrap());
    vm.assert_stopped().await;
    assert!(!vm.resumed());
}

/// And its slow copy doesn't lock out a deploy or a deletion for long.
#[tokio::test]
async fn an_idle_vm_that_must_stop_by_now_doesnt_copy_on() {
    let vm = Vm::running("sleeps-soon", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    assert!(vm.sleep(true).await.unwrap());
    skip(MOST_GRACE).await;
    assert!(timeout(GRACE * 3, sleep).await.expect("soon").unwrap());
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
    assert!(sleep.await.unwrap());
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
    let _ = timeout(SOON, teardown(vm.planes(), vm.id.into()))
        .await
        .expect("at once");
    assert!(sleep.await.unwrap());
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
    assert!(sleep.await.unwrap());
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_goes_on().await;
}

/// Such as a full disk: the VM sleeps the next time, with a snapshot.
#[tokio::test]
async fn a_vm_sleeps_after_a_snapshot_that_failed() {
    let vm = Vm::running("sleeps-again", Makes::FailsOnce).await;
    assert!(vm.sleep(false).await.unwrap());
    vm.assert_goes_on().await;
    assert!(vm.sleep(false).await.unwrap());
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
        assert!(vm.sleep(false).await.unwrap());
        vm.assert_goes_on().await;

        // A server that doesn't know finds out, at no more cost than that.
        vm.adopt_anew().await;
        assert!(vm.sleep(false).await.unwrap());
        vm.assert_goes_on().await;
        assert_eq!(vm.asked("PATCH /vm HTTP/1.1 Paused"), 2);
        assert_eq!(vm.asked("GET /_jkbase/sync"), 2);

        assert!(vm.sleep(false).await.unwrap());
        vm.assert_stopped().await;
        assert_eq!(vm.asked("PATCH /vm HTTP/1.1 Paused"), 2);
        assert_eq!(vm.asked("GET /_jkbase/sync"), 3);
        let plat = vm.platform.lock().await;
        assert!(plat.store.get_snapshot_meta(id).unwrap().is_none());
    }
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
    assert!(sleep.await.unwrap());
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
    let waited_for = cases.map(|(id, makes, room, must_stop)| async move {
        let vm = Vm::running(id, makes).await;
        vm.platform.lock().await.sleeps.rooms.in_test = Some(room);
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
            assert!(vm.sleep(true).await.unwrap());
        } else {
            vm.platform.lock().await.sleeps.call_off(id);
        }
        (id, vm, sleep)
    });
    let waited_for = futures_util::future::join_all(waited_for).await;
    skip(MOST_GRACE).await;
    let all = waited_for.into_iter().map(|(id, vm, sleep)| async move {
        let ended = timeout(SOON, sleep).await;
        assert!(ended.unwrap_or_else(|_| panic!("{id}: no end")).unwrap());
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
    skip(MOST_GRACE).await;
    assert!(timeout(SOON, sleep).await.expect("an end").unwrap());
    vm.assert_stopped().await;
}

/// The VM must be able to sleep if its memory can't be read in, only not so well.
#[tokio::test]
async fn memory_is_read_in_or_done_without() {
    let vm = Vm::running("sleeps-read", Makes::Small).await;
    assert!(ready_to_sleep(&vm.platform, vm.id).await);
    assert!(ready_to_sleep(&vm.platform, "sleeps-nobody").await);
}

/// The sleep holds the VM's lock, and yet whoever needs that gets it soon, at whatever stage: with the
/// VM up again, or stopped if its Firecracker hangs.
#[tokio::test]
async fn a_sleep_lets_go_of_the_lock_at_any_stage() {
    let stages = [
        ("sleeps-lock-sync", Makes::SyncHangs, "GET /_jkbase/sync"),
        ("sleeps-lock-pause", Makes::PauseWaits, "PATCH /vm "),
        ("sleeps-lock-ram", Makes::Hangs, "PUT /snapshot/create"),
        ("sleeps-lock-copy", Makes::Endless, ""),
        ("sleeps-lock-up", Makes::ResumeHangs, ""),
    ];
    // Time skipped for one is skipped for all: only once those that get up have done so.
    let only_hung = tokio::sync::Barrier::new(stages.len());
    let only_hung = &only_hung;
    let all = stages.map(|(id, makes, stage)| async move {
        let hangs = matches!(makes, Makes::Hangs | Makes::ResumeHangs);
        let vm = Vm::running(id, makes).await;
        let sleep = vm.sleep(false);
        match stage {
            "" => vm.copying().await,
            asked => vm.asked_for(asked).await,
        }
        let answered = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            vm.let_pause();
            if hangs && only_hung.wait().await.is_leader() {
                skip(GRACE - Duration::from_millis(500)).await;
            }
        };
        let (lock, ()) = tokio::join!(lock_vm(&vm.platform, id, SOON), answered);
        lock.unwrap_or_else(|| panic!("{id}: still locked"));
        assert!(sleep.await.unwrap());
        if hangs {
            vm.assert_stopped().await;
        } else {
            vm.assert_goes_on().await;
            if only_hung.wait().await.is_leader() {
                skip(GRACE - Duration::from_millis(500)).await;
            }
        }
    });
    futures_util::future::join_all(all).await;
}

/// They queue when the sleep has the lock already, but hasn't begun: there is none yet to call off.
#[tokio::test]
async fn a_vm_somebody_queues_for_doesnt_go_to_sleep() {
    let vm = Vm::running("sleeps-queue", Makes::Small).await;
    let lock = lock_vm(&vm.platform, vm.id, SOON).await.unwrap();
    let platform = vm.platform.clone();
    let waiting = tokio::spawn(async move { lock_vm(&platform, "sleeps-queue", SOON).await });
    while !lock.waited_for() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (p, r, s) = (&vm.platform, &vm.routing, &vm.shipper);
    hibernate_project(&lock, p, r, s, Why::Idle { held: &|_| false }).await;
    vm.assert_goes_on().await;
    assert_eq!(vm.asked("PATCH /vm "), 0);
    // Not for one that must stop.
    hibernate_project(&lock, p, r, s, Why::MustStop).await;
    vm.assert_stopped().await;
    drop(lock);
    assert!(waiting.await.unwrap().is_some());
}

/// Both end the VM, at once and not after its copy.
#[tokio::test]
async fn a_deploy_and_a_database_drop_dont_wait_for_a_sleep() {
    for id in ["sleeps-redeploy", "sleeps-drop.db"] {
        let vm = Vm::running(id, Makes::Endless).await;
        let sleep = vm.sleep(false);
        vm.copying().await;
        let planes = vm.planes();
        if let Some(project) = id.strip_suffix(".db") {
            let dropped = drop_dedicated_db(planes.platform, project.into());
            // It fails to remove the network device that there isn't.
            let dropped = timeout(SOON, dropped).await.expect("at once");
            assert!(!matches!(dropped, Ok(DbDropOutcome::Busy)));
        } else {
            // No image can be built of it.
            make_unbootable(&vm.dir.path().join("hosting").join(id).join("live"));
            let deployed = deploy(planes, id.into(), DeployCommit::unobserved());
            assert!(timeout(SOON, deployed).await.expect("at once").is_err());
        }
        assert!(sleep.await.unwrap());
        assert!(!vm.alive(), "{id}");
        assert!(!vm.platform.lock().await.vms.contains_key(id));
    }
}

/// Its disk is another host's: it is dead at once, and its copy doesn't keep the disk for minutes.
#[tokio::test]
async fn a_lost_lease_ends_a_sleep() {
    let vm = Vm::running("sleeps-fenced", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    let token = vm.platform.lock().await.disk_tokens[vm.id].clone();
    let fenced = self_fence_project(&vm.platform, &vm.routing, vm.id, &token).await;
    assert_eq!(fenced, Fenced::KilledOnly);
    assert!(timeout(SOON, sleep).await.expect("soon").unwrap());
    assert!(!vm.resumed());
    vm.assert_stopped().await;
}

/// A host that the project gave up during the sleep isn't its own any more.
#[tokio::test]
async fn a_vm_that_gets_up_gets_back_only_its_own_hosts() {
    let vm = Vm::running("sleeps-hosts", Makes::Endless).await;
    let host = "gone.example".to_string();
    vm.routing.write().await.insert(host.clone(), vm.ip.clone());
    let sleep = vm.sleep(false);
    vm.copying().await;
    assert!(vm.routing.read().await.is_empty());
    vm.visit().await.unwrap();
    assert!(sleep.await.unwrap());
    vm.assert_goes_on().await;
    assert!(!vm.routing.read().await.contains_key(&host));
}

/// Only a write known to be lost leaves the mark: no copy of the disk until the VM boots anew.
#[test]
fn a_flush_that_lost_a_write_leaves_the_mark() {
    let dir = tempfile::tempdir().unwrap();
    let doubt = Doubt::new(dir.path().join("mark"), "1-1");
    let flush = |r: fn() -> Result<()>| {
        flush(Some(&doubt), &|| {
            assert!(MOVING.try_write().is_err(), "an exit doesn't wait for it");
            r()
        })
    };
    assert!(flush(|| Ok(())).unwrap());
    assert!(flush(|| bail!("the VM is gone")).is_err());
    doubt.check().unwrap();
    let lost = || Err(WriteFailed(std::io::ErrorKind::Other.into()).into());
    assert!(flush(lost).unwrap_err().is::<WriteFailed>());
    assert!(doubt.is_lasting());
    // Its next sleep is flushed all the same, and changes nothing about that.
    assert!(flush(|| Ok(())).unwrap());
    assert!(doubt.is_lasting());
}

#[test]
fn no_sleep_while_an_earlier_flush_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let doubt = Doubt::new(dir.path().join("mark"), "1-1");
    let ready = Cell::new(true);
    let earlier = flush(Some(&doubt), &|| {
        ready.set(flush(Some(&doubt), &|| unreachable!("two at once"))?);
        Ok(())
    });
    assert!(earlier.unwrap() && !ready.get());
}

#[test]
fn without_room_for_the_mark_the_flush_is_done_all_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let place = dir.path().join("full");
    let doubt = Doubt::new(place.join("mark"), "1-1");
    let times = Cell::new(0);
    let flushed = flush(Some(&doubt), &|| {
        times.set(times.get() + 1);
        Ok(())
    });
    assert!(flushed.unwrap());
    assert_eq!(times.get(), 1);
    // There is room again by the time a write fails.
    let lost = flush(Some(&doubt), &|| {
        std::fs::create_dir(&place).unwrap();
        Err(WriteFailed(std::io::ErrorKind::Other.into()).into())
    });
    assert!(lost.unwrap_err().is::<WriteFailed>() && doubt.is_lasting());
}
