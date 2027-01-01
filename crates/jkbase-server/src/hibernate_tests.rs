//! Races of a hibernation with a deploy, a delete, a wake and a self-fence, and guests that hang.

use super::*;
use crate::self_fence::{Fenced, self_fence_project};
use crate::vm_test_host::{Host, SOON, skip, until};
use jkbase_control::api::DbDropOutcome;
use jkbase_proxy::WakeError;
use std::time::Instant;
use tokio::task::JoinHandle;

const A: &str = "vmops-a";
const SNAPSHOT: &str = "/snapshot/create";

impl Host {
    /// Hibernate `id` in the background, up to where it works on the VM.
    async fn hibernating(&self, id: &str) -> JoinHandle<bool> {
        let (p, vm) = (self.planes.clone(), id.to_string());
        let asleep = tokio::spawn(async move {
            hibernate_if_free(&vm, &p.platform, &p.routing, &p.shipper, Why::MustStop).await
        });
        let asked = Instant::now();
        while self.state(id).await != Some(VmLifecycle::Hibernating) {
            assert!(asked.elapsed() < Duration::from_secs(5), "never began");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        asleep
    }
}

/// An app's and a database VM's: a snapshot, nothing held, and out of the routes at once.
#[tokio::test]
async fn a_hibernation_leaves_a_snapshot_and_holds_nothing() {
    let h = Host::new();
    for id in [A, "vmops-a.db"] {
        let reaper = h.run_vm(id).await.dies_when_killed();
        let guest = h.guest(id, &[SNAPSHOT]).await;
        let visits = h.plat().await.vm_ends.life(id);
        let asleep = h.hibernating(id).await;
        assert!(!h.routed(id).await);
        assert!(!visits.has_stopped(), "it may still be called off");
        guest.let_go();
        assert!(asleep.await.unwrap());
        // What has begun is in the snapshot.
        assert!(visits.has_stopped() && !visits.over().is_cancelled());
        h.assert_settled(id).await;
        let plat = h.plat().await;
        let meta = plat.store.get_snapshot_meta(id).unwrap().unwrap();
        assert_eq!(meta.deployment_version, Some(1));
        assert!(plat.vm_incarnations.current(id).is_none());
        reaper.join().unwrap();
    }
    let project = h.plat().await.store.get_project(A).unwrap().unwrap();
    assert_eq!(project.state, ProjectState::Hibernated);
}

#[tokio::test]
async fn a_deploy_waits_for_the_hibernation() {
    let h = Host::new();
    let _reaper = h.run_vm(A).await.dies_when_killed();
    let guest = h.guest(A, &[SNAPSHOT]).await;
    let asleep = h.hibernating(A).await;
    let (commit, mut committed) = jkbase_control::api::DeployCommit::channel();
    let deploy = crate::vm_ops::deploy(h.planes.clone(), A.into(), commit);
    let deploy = tokio::spawn(deploy);
    tokio::time::sleep(SOON).await;
    assert!(committed.try_recv().is_err(), "both at once");
    guest.let_go();
    assert!(asleep.await.unwrap());
    // It ends at a tree no image can be built of, past its commit point.
    assert!(deploy.await.unwrap().is_err());
    assert!(committed.try_recv().is_ok());
    h.assert_settled(A).await;
    assert!(!h.has_snapshot(A).await, "of the version before");
}

/// The loops don't wait for a deploy, and leave the VM and its routes alone.
#[tokio::test]
async fn a_hibernation_skips_a_vm_being_deployed() {
    let h = Host::new();
    let child = h.run_vm(A).await;
    let deploy = tokio::spawn(h.deploy(A));
    h.stopping(A).await;
    let p = &h.planes;
    let tried = hibernate_if_free(A, &p.platform, &p.routing, &p.shipper, Why::MustStop);
    let free = tokio::time::timeout(SOON, tried).await;
    assert!(!free.expect("it waits"));
    assert_eq!(h.state(A).await, Some(VmLifecycle::Running));
    assert!(h.routed(A).await && h.plat().await.disk_tokens.contains_key(A));
    drop(child);
    assert!(deploy.await.unwrap().is_err());
    h.assert_settled(A).await;
}

#[tokio::test]
async fn a_delete_and_a_db_drop_wait_for_the_hibernation() {
    let h = Host::new();
    for id in [A, "vmops-a.db"] {
        let _reaper = h.run_vm(id).await.dies_when_killed();
        let guest = h.guest(id, &[SNAPSHOT]).await;
        let asleep = h.hibernating(id).await;
        let gone = if id == A {
            tokio::spawn(h.teardown(A))
        } else {
            let dropped = h.drop_db(A);
            tokio::spawn(async move {
                assert_eq!(dropped.await?, DbDropOutcome::Dropped);
                Ok(())
            })
        };
        tokio::time::sleep(SOON).await;
        assert!(h.image(id).exists(), "destroyed under a live VM");
        guest.let_go();
        assert!(asleep.await.unwrap());
        gone.await.unwrap().unwrap();
        h.assert_gone(id).await;
        assert!(!h.has_snapshot(id).await);
    }
}

/// A visitor during a hibernation boots nothing beside the paused VM. Its own wake, once the VM
/// sleeps, ends at the throttle here.
#[tokio::test]
async fn a_visitor_waits_for_the_hibernation() {
    let h = Host::new();
    let _reaper = h.run_vm(A).await.dies_when_killed();
    let guest = h.guest(A, &[SNAPSHOT]).await;
    std::fs::create_dir_all(h.live(A)).unwrap();
    let asleep = h.hibernating(A).await;
    let (woken, ()) = tokio::join!(h.wake(A), async {
        tokio::time::sleep(SOON).await;
        assert_eq!(h.state(A).await, Some(VmLifecycle::Hibernating));
        let mut plat = h.plat().await;
        plat.wake_failures.insert(A.into(), Instant::now());
        drop(plat);
        guest.let_go();
    });
    assert!(matches!(woken, Err(WakeError::RateLimited(_))), "{woken:?}");
    assert!(asleep.await.unwrap());
    h.assert_settled(A).await;
    assert!(h.has_snapshot(A).await);
}

/// What sleeps already keeps its snapshot, and what a wake left halfway is the next wake's to clear.
#[tokio::test]
async fn only_a_running_vm_is_hibernated() {
    let h = Host::new();
    let p = &h.planes;
    for state in [VmLifecycle::Waking, VmLifecycle::Hibernated] {
        h.plat().await.vm_states.insert(A.into(), state);
        assert!(hibernate_if_free(A, &p.platform, &p.routing, &p.shipper, Why::MustStop).await);
        assert_eq!(h.state(A).await, Some(state));
    }
}

/// A connection that came between the idle loop's look and the VM's lock keeps the VM; a hibernation
/// that must win doesn't ask.
#[tokio::test]
async fn a_vm_in_use_stays_up_unless_it_must_sleep() {
    let h = Host::new();
    let mut child = h.run_vm(A).await;
    let p = &h.planes;
    let held = |id: &str| id == A;
    let idle = Why::Idle { held: &held };
    assert!(hibernate_if_free(A, &p.platform, &p.routing, &p.shipper, idle).await);
    assert_eq!(h.state(A).await, Some(VmLifecycle::Running));
    assert!(!child.killed());
    let _reaper = child.dies_when_killed();
    assert!(hibernate_if_free(A, &p.platform, &p.routing, &p.shipper, Why::MustStop).await);
    h.assert_settled(A).await;
}

/// `Running` without a VM would answer every visitor with an error, for good.
#[tokio::test]
async fn a_running_state_without_a_vm_is_settled() {
    let h = Host::new();
    let child = h.run_vm(A).await;
    h.plat().await.vms.remove(A);
    drop(child);
    let p = &h.planes;
    assert!(hibernate_if_free(A, &p.platform, &p.routing, &p.shipper, Why::MustStop).await);
    h.assert_settled(A).await;
}

/// The lease is lost while the snapshot is written: the VM is killed at once, and the snapshot, older
/// than what another host may write by now, isn't kept.
#[tokio::test]
async fn a_vm_fenced_during_its_hibernation_keeps_no_snapshot() {
    let h = Host::new();
    let mut child = h.run_vm(A).await;
    let guest = h.guest(A, &[SNAPSHOT]).await;
    let asleep = h.hibernating(A).await;
    let token = h.plat().await.disk_tokens[A].clone();
    let p = &h.planes;
    let fenced = self_fence_project(&p.platform, &p.routing, A, &token).await;
    assert_eq!(fenced, Fenced::KilledOnly);
    assert!(child.killed());
    guest.let_go();
    assert!(asleep.await.unwrap());
    h.assert_settled(A).await;
    assert!(!h.has_snapshot(A).await);
}

/// A guest that hangs, in its agent or its Firecracker, or one that won't die, holds up its own
/// project only.
#[tokio::test]
async fn a_stuck_guest_does_not_stall_another_project() {
    for held in ["/_jkbase/health", "/vm", "unkillable"] {
        let h = Host::new();
        let stuck = h.run_vm(A).await;
        let guest = h.guest(A, &[held]).await;
        if held == "unkillable" {
            // No agent answers: it is force-stopped.
            h.plat().await.store.remove_vm_allocation(A).unwrap();
        }
        let asleep = h.hibernating(A).await;
        tokio::time::sleep(SOON).await;
        let _reaper = h.run_vm("vmops-b").await.dies_when_killed();
        let done = tokio::time::timeout(Duration::from_secs(5), h.deploy("vmops-b")).await;
        assert!(done.is_ok(), "{held}: the other project is held up");
        h.assert_settled("vmops-b").await;
        drop(stuck);
        guest.let_go();
        assert!(asleep.await.unwrap());
        h.assert_settled(A).await;
    }
}

/// The guest is asked to write its pages to the disk, last of all. One that never answers, to that and to
/// the log fetch before it, costs each bound once.
#[tokio::test]
async fn a_guest_that_does_not_answer_the_sync_still_hibernates() {
    const LOGS: &str = "/_jkbase/logs";
    const SYNC: &str = "/_jkbase/sync";
    let h = Host::new();
    let _reaper = h.run_vm(A).await.dies_when_killed();
    let guest = h.guest(A, &[SYNC, LOGS]).await;
    // Tokio's clock, which counts what is skipped.
    let began = tokio::time::Instant::now();
    let asleep = h.hibernating(A).await;
    for (asked, later) in [(LOGS, Some(SYNC)), (SYNC, None)] {
        until(asked, async || guest.was_asked(asked)).await;
        assert!(
            !later.is_some_and(|l| guest.was_asked(l)),
            "it writes on after its flush"
        );
        skip(LAST_WORDS - Duration::from_millis(100)).await;
    }
    assert!(asleep.await.unwrap());
    assert!(began.elapsed() < 2 * LAST_WORDS + Duration::from_secs(2));
    h.assert_settled(A).await;
    assert!(h.has_snapshot(A).await);
}
