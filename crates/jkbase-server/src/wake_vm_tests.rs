//! Wakes whose visitor leaves, meets another, or finds a VM that runs without a route.

use super::*;
use crate::deploy::handle_deploy;
use crate::teardown::handle_teardown;
use crate::vm_test_host::{Host, until};
use jkbase_proxy::{DomainTarget, WakeError};
use std::sync::atomic::Ordering::SeqCst;

/// Firecracker's request to start the guest.
const START: &str = "/actions";

async fn assert_up(h: &Host, starts: usize) {
    assert_eq!(h.route().await.as_ref(), Some(&h.ip));
    assert_eq!(h.starts(), starts);
    let plat = h.plat().await;
    assert_eq!(plat.vm_states.get(h.id), Some(&VmLifecycle::Running));
    assert!(plat.vms.contains_key(h.id) && !plat.wake_failures.contains_key(h.id));
}

/// Nothing of the boot is left, and the next one starts over.
async fn assert_cleaned_up(h: &Host) {
    until("the failure is on record", async || {
        h.plat().await.wake_failures.contains_key(h.id)
    })
    .await;
    assert_eq!(h.route().await, None);
    let mut plat = h.plat().await;
    assert_ne!(plat.vm_states.get(h.id), Some(&VmLifecycle::Waking));
    assert_ne!(plat.vm_states.get(h.id), Some(&VmLifecycle::Running));
    assert!(!plat.vms.contains_key(h.id) && !plat.deploying.contains(h.id));
    assert!(plat.store.get_vm_allocation(h.id).unwrap().is_none());
    plat.wake_failures.clear();
}

/// The visitor leaves while Firecracker starts, before there is a VM to speak of.
#[tokio::test]
async fn a_cold_boot_finishes_without_its_visitor() {
    let h = Host::new("wvt-leaves-early", START);
    h.guest.agent_up();
    h.visitor_leaves("start", async || h.guest.was_asked(START))
        .await;
    h.guest.go.add_permits(100);
    until("routed", async || h.route().await.is_some()).await;
    assert_up(&h, 1).await;
}

/// The visitor leaves once the VM is `Running`, while its agent isn't up yet: it used to stay so, with
/// no route, and every later visit failed.
#[tokio::test]
async fn a_cold_boot_is_routed_without_its_visitor() {
    let h = Host::new("wvt-leaves-late", "");
    h.visitor_leaves("running", async || {
        h.state().await == Some(VmLifecycle::Running)
    })
    .await;
    h.guest.agent_up();
    until("routed", async || h.route().await.is_some()).await;
    assert_up(&h, 1).await;
    assert_eq!(h.wake().await.unwrap(), h.ip);
}

/// Whoever comes meanwhile waits for the boot that is at work, at either stage, and starts none.
#[tokio::test]
async fn a_second_visitor_joins_the_boot_the_first_left() {
    let h = Host::new("wvt-second", START);
    h.visitor_leaves("start", async || h.guest.was_asked(START))
        .await;
    let second = tokio::spawn(h.wake());
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.guest.go.add_permits(100);
    until("running", async || {
        h.state().await == Some(VmLifecycle::Running)
    })
    .await;
    let third = tokio::spawn(h.wake());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!second.is_finished() && !third.is_finished());
    h.guest.agent_up();
    assert_eq!(second.await.unwrap().unwrap(), h.ip);
    assert_eq!(third.await.unwrap().unwrap(), h.ip);
    assert_up(&h, 1).await;
}

#[tokio::test]
async fn a_cold_boot_that_fails_without_its_visitor_leaves_nothing() {
    let h = Host::new("wvt-fails", START);
    h.guest.broken.store(true, SeqCst);
    h.visitor_leaves("start", async || h.guest.was_asked(START))
        .await;
    h.guest.go.add_permits(100);
    assert_cleaned_up(&h).await;

    h.guest.broken.store(false, SeqCst);
    h.guest.agent_up();
    assert_eq!(h.wake().await.unwrap(), h.ip);
    assert_up(&h, 2).await;
}

/// It fails after the VM is committed: the agent never answers.
#[tokio::test]
async fn a_committed_vm_whose_agent_never_answers_is_stopped() {
    let h = Host::new("wvt-silent", "");
    h.visitor_leaves("running", async || {
        h.state().await == Some(VmLifecycle::Running)
    })
    .await;
    assert_cleaned_up(&h).await;
}

/// A failed boot throttles the next, as any failed wake does.
#[tokio::test]
async fn a_failed_cold_boot_is_throttled() {
    let h = Host::new("wvt-throttled", "");
    h.guest.broken.store(true, SeqCst);
    let first = h.wake().await;
    assert!(matches!(first, Err(WakeError::Unavailable(_))), "{first:?}");
    let next = h.wake().await;
    assert!(matches!(next, Err(WakeError::RateLimited(_))), "{next:?}");
    assert_eq!(h.starts(), 1);
}

#[tokio::test]
async fn a_running_vm_without_a_route_is_routed() {
    let h = Host::new("wvt-unrouted", "");
    h.run_unrouted().await;
    h.guest.agent_up();
    // Two at once: one puts it right, the other waits.
    let (a, b) = tokio::join!(h.wake(), h.wake());
    assert_eq!((a.unwrap(), b.unwrap()), (h.ip.clone(), h.ip.clone()));
    assert_up(&h, 0).await;
}

/// Its agent doesn't answer until it is started again.
#[tokio::test]
async fn a_running_vm_without_a_route_that_is_silent_is_restarted() {
    let h = Host::new("wvt-unrouted-dead", "");
    h.run_unrouted().await;
    let woken = tokio::spawn(h.wake());
    until("started again", async || h.starts() == 1).await;
    h.guest.agent_up();
    assert_eq!(woken.await.unwrap().unwrap(), h.ip);
    assert_up(&h, 1).await;
}

/// Without a handle nobody can tell whose agent answers at the address.
#[tokio::test]
async fn a_vm_that_is_not_ours_to_vouch_for_is_restarted_not_routed() {
    let h = Host::new("wvt-no-handle", "");
    h.run_unrouted().await;
    h.guest.agent_up();
    let mut vm = h.plat().await.vms.remove(h.id).unwrap();
    assert_eq!(h.wake().await.unwrap(), h.ip);
    assert_up(&h, 1).await;
    vm.stop().await.unwrap();
}

/// A deploy between its commit and its route looks the same, and is left to finish.
#[tokio::test]
async fn a_deploy_at_work_is_not_repaired() {
    let h = Host::new("wvt-deploying", "");
    h.run_unrouted().await;
    h.guest.agent_up();
    let deploying = h.plat().await.deploying.begin(h.id);
    let visit = tokio::spawn(h.wake());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!visit.is_finished());
    assert_eq!(h.route().await, None);
    drop(deploying);
    // It ended without a route. The next visit puts that right.
    visit.await.unwrap().unwrap_err();
    assert_eq!(h.wake().await.unwrap(), h.ip);
}

#[tokio::test]
async fn a_deleted_projects_vm_is_not_routed() {
    let h = Host::new("wvt-deleted", "");
    h.run_unrouted().await;
    h.guest.agent_up();
    h.plat().await.store.delete_project(h.id).unwrap();
    let (p, r, d) = (h.platform.clone(), h.routing.clone(), h.domains.clone());
    let woken = wake_project_inner(h.id, p, r, d, h.shipper.clone()).await;
    woken.unwrap_err();
    assert_eq!(h.route().await, None);
    assert_eq!(h.state().await, Some(VmLifecycle::Running), "for teardown");
}

/// A host that belongs to another project stays with it, whatever its name.
#[tokio::test]
async fn another_projects_host_is_not_routed_here() {
    let h = Host::new("wvt-other-host", "");
    let theirs = DomainTarget {
        project_id: "someone-else".into(),
        site: None,
        acme_delegation: None,
    };
    h.domains.write().await.insert(h.id.into(), theirs);
    register_routes(&*h.plat().await, &h.routing, &h.domains, h.id, &h.ip)
        .await
        .unwrap();
    assert_eq!(h.route().await, None);
}

/// A delete and a deploy wait for the cold boot, also past its commit, rather than working on its VM.
#[tokio::test]
async fn a_delete_and_a_deploy_wait_for_a_cold_boot() {
    let h = Host::new("wvt-excluded", "");
    h.visitor_leaves("running", async || {
        h.state().await == Some(VmLifecycle::Running)
    })
    .await;
    let (p, r, d) = (h.platform.clone(), h.routing.clone(), h.domains.clone());
    let commit = jkbase_control::api::DeployCommit::unobserved();
    let deploy = handle_deploy(h.id, p, r, d, h.shipper.clone(), commit);
    let teardown = handle_teardown(h.id, &h.platform);
    for early in [
        tokio::time::timeout(Duration::from_millis(500), deploy).await,
        tokio::time::timeout(Duration::from_millis(500), teardown).await,
    ] {
        assert!(early.is_err(), "didn't wait: {early:?}");
    }
    assert!(h.plat().await.vms.contains_key(h.id));
    h.guest.agent_up();
    until("routed", async || h.route().await.is_some()).await;
    assert_up(&h, 1).await;
    handle_teardown(h.id, &h.platform).await.unwrap();
    assert_eq!(h.state().await, None);
}
