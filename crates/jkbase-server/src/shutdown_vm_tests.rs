//! The shutdown's hibernation of VMs that another operation has.

use super::*;
use crate::vm_test_host::{ATTACH, Host, SOON};
use tokio::time::Instant;

const A: &str = "vmops-a";
const B: &str = "vmops-b";

async fn pass(h: &Host, sigterm_at: Instant) -> ShutdownOutcome {
    let p = h.planes.clone();
    let (_, outcome) = hibernation_pass(p.platform, p.routing, p.shipper, sigterm_at).await;
    outcome
}

/// It is waited for until the launch window ends, then left as it is; the others hibernate.
#[tokio::test]
async fn a_busy_vm_is_left_running() {
    let h = Host::new();
    let _child = h.run_vm(A).await;
    let _reaper = h.run_vm(B).await.dies_when_killed();
    h.guest(B, &[]).await;
    let _held = h.plat().await.vm_locks.try_lock(A);
    let began = Instant::now();
    let sigterm_at = began - (SHUTDOWN_LAUNCH_WINDOW - Duration::from_secs(2));
    let outcome = pass(&h, sigterm_at).await;
    assert!(began.elapsed() < Duration::from_secs(6));
    assert_eq!(outcome.left_running, [A]);
    assert_eq!(outcome.unsettled, 0);
    h.assert_settled(B).await;
    assert!(h.has_snapshot(B).await);
    assert_eq!(h.state(A).await, Some(VmLifecycle::Running));
    assert!(h.routed(A).await);
    let plat = h.plat().await;
    assert!(plat.vms.contains_key(A) && plat.disk_tokens.contains_key(A));
}

/// The one it waited for may have changed: hibernated if it still runs, else left alone.
#[tokio::test]
async fn a_vm_that_becomes_free_is_looked_at_again() {
    for still_runs in [true, false] {
        let h = Host::new();
        let vm = h.run_vm(A).await;
        // The one that nobody stops ends with the test.
        let _left = if still_runs {
            vm.dies_when_killed();
            None
        } else {
            Some(vm)
        };
        h.guest(A, &[]).await;
        let held = h.plat().await.vm_locks.try_lock(A);
        let (outcome, ()) = tokio::join!(pass(&h, Instant::now()), async {
            tokio::time::sleep(SOON).await;
            if !still_runs {
                let mut plat = h.plat().await;
                plat.vm_states.insert(A.into(), VmLifecycle::Hibernated);
            }
            drop(held);
        });
        assert!(outcome.left_running.is_empty() && outcome.unsettled == 0);
        assert_eq!(h.state(A).await, Some(VmLifecycle::Hibernated));
        assert_eq!(h.plat().await.vms.contains_key(A), !still_runs);
        assert_eq!(h.has_snapshot(A).await, still_runs);
    }
}

/// A VM that a visitor wakes at the SIGTERM is hibernated once it is up, not killed with the server.
#[tokio::test]
async fn a_vm_that_is_waking_is_hibernated_too() {
    let (h, id) = (Host::new(), "wake-stop");
    let (_guest, disk) = h.sleeping(id, &[ATTACH]).await;
    let woken = tokio::spawn(h.wake(id));
    while !disk.attaching.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(!woken.is_finished(), "the wake ended before its disk");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (outcome, ()) = tokio::join!(pass(&h, Instant::now()), async {
        tokio::time::sleep(SOON).await;
        disk.go.add_permits(1000);
    });
    woken.await.unwrap().unwrap();
    assert!(outcome.left_running.is_empty() && outcome.unsettled == 0);
    h.assert_settled(id).await;
    assert!(h.has_snapshot(id).await);
}

/// So is one that its visitor's wake deploys, for want of an allocation.
#[tokio::test]
async fn a_vm_that_a_wake_deploys_is_hibernated_too() {
    let (h, id) = (Host::new(), "wake-stop-anew");
    let (_guest, disk) = h.sleeping(id, &[ATTACH]).await;
    h.unallocate(id).await;
    let woken = tokio::spawn(h.wake(id));
    while !disk.attaching.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(!woken.is_finished(), "the wake ended before its disk");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (outcome, ()) = tokio::join!(pass(&h, Instant::now()), async {
        tokio::time::sleep(SOON).await;
        disk.go.add_permits(1000);
    });
    woken.await.unwrap().unwrap();
    assert!(outcome.left_running.is_empty() && outcome.unsettled == 0);
    h.assert_settled(id).await;
    assert!(h.has_snapshot(id).await);
}

/// The busy ones would keep every slot until the launch window ends.
#[tokio::test]
async fn the_free_vms_are_hibernated_first() {
    let h = Host::new();
    let _reaper = h.run_vm(B).await.dies_when_killed();
    h.guest(B, &[]).await;
    let mut held = vec![];
    for id in (0..100).map(|i| format!("busy-{i}")) {
        let mut plat = h.plat().await;
        held.push(plat.vm_locks.try_lock(&id).unwrap());
        plat.vm_states.insert(id, VmLifecycle::Running);
    }
    let sigterm_at = Instant::now() - (SHUTDOWN_LAUNCH_WINDOW - Duration::from_secs(2));
    let outcome = pass(&h, sigterm_at).await;
    assert_eq!(outcome.left_running.len(), held.len());
    h.assert_settled(B).await;
    assert!(h.has_snapshot(B).await);
}

/// The snapshots it wrote are for the next start: no visitor uses one up any more.
#[tokio::test]
async fn nothing_is_woken_after_the_pass() {
    let (h, id) = (Host::new(), "wake-stopped");
    h.sleeping(id, &[]).await;
    h.wake(id).await.unwrap();
    let outcome = pass(&h, Instant::now()).await;
    assert!(outcome.left_running.is_empty());
    assert!(h.wake(id).await.is_err());
    assert_eq!(h.starts(), 1);
    assert!(h.has_snapshot(id).await);
}
