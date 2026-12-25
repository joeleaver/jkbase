//! Wakes whose visitor leaves, meets another, or finds a VM that runs without a route.

use super::*;
use crate::deploy::handle_deploy;
use crate::teardown::handle_teardown;
use crate::vm_test_host::{Host, until};
use jkbase_common::routing::drop_vm_routes;
use jkbase_control::store::{DomainKind, DomainRecord, DomainStatus};
use jkbase_proxy::WakeError;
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

/// However often it fails, it has the one slot: they'd run out for everybody else.
#[tokio::test]
async fn a_cold_boot_that_keeps_failing_keeps_to_one_slot() {
    let h = Host::new("wvt-fails-on", "");
    h.guest.broken.store(true, SeqCst);
    for n in 1..=4 {
        assert!(h.wake().await.is_err());
        assert_cleaned_up(&h).await;
        assert_eq!(h.starts(), n);
        let plat = h.plat().await;
        let resting = plat.store.retired_slots(&plat.host_id).unwrap();
        assert_eq!(resting.len(), 1, "after {n}");
        assert_eq!(resting[0].alloc.ip, h.ip);
    }
}

/// The database's slot is taken with the app's. While the app comes up nobody wakes a database that
/// isn't there yet, and if it doesn't, the slot is given up.
#[tokio::test]
async fn a_new_databases_slot_waits_for_its_boot_or_goes() {
    let h = Host::new("wvt-db-slot", START);
    let live = h.plat().await.data_dir.join("hosting/wvt-db-slot/live");
    std::fs::write(live.join("_database.json"), r#"{"tier":"dedicated"}"#).unwrap();
    h.guest.broken.store(true, SeqCst);
    h.visitor_leaves("start", async || h.guest.was_asked(START))
        .await;
    let store = h.plat().await.store.clone();
    assert!(store.get_vm_allocation("wvt-db-slot.db").unwrap().is_some());
    let (p, r, d) = (h.platform.clone(), h.routing.clone(), h.domains.clone());
    let reach = crate::wake::wake_db_reach(h.id, p, r, d, h.shipper.clone()).await;
    let Err(WakeError::Unavailable(why)) = reach else {
        panic!("woken");
    };
    assert!(why.contains("isn't provisioned"), "{why}");

    h.guest.go.add_permits(100);
    assert_cleaned_up(&h).await;
    assert!(store.get_vm_allocation("wvt-db-slot.db").unwrap().is_none());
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

/// The app gave its id's own label up and another tenant claimed it: neither gets the other's VM.
#[tokio::test]
async fn an_app_whose_label_is_another_projects_keeps_to_its_own_vm() {
    let h = Host::new("wvt-other-label", "");
    let host = |host: &str, project: &str| DomainRecord {
        host: host.into(),
        project_id: project.into(),
        tenant_id: "t".into(),
        site: None,
        kind: DomainKind::Custom,
        status: DomainStatus::Active,
        token: String::new(),
        created_at: 0,
        acme_delegation: None,
    };
    {
        let plat = h.plat().await;
        for d in [host(h.id, "someone-else"), host("a.example.com", h.id)] {
            assert!(plat.store.claim_domain(&d).unwrap());
        }
    }
    let theirs = [(h.id, "192.0.2.9"), ("vm:someone-else", "192.0.2.9")];
    let theirs = theirs.map(|(k, ip)| (k.to_string(), ip.to_string()));
    h.routing.write().await.extend(theirs.clone());

    h.guest.agent_up();
    let (first, second) = tokio::join!(h.wake(), h.wake());
    assert_eq!(
        (first.unwrap(), second.unwrap()),
        (h.ip.clone(), h.ip.clone())
    );
    assert_eq!(h.wake().await.unwrap(), h.ip);
    assert_up(&h, 1).await;
    {
        let routes = h.routing.read().await;
        assert_eq!(routes[h.id], "192.0.2.9");
        assert_eq!(routes["a.example.com"], h.ip);
    }

    // Its VM goes, and only its own routes with it.
    drop_vm_routes(&mut *h.routing.write().await, h.id);
    assert_eq!(*h.routing.read().await, theirs.into());
}

/// A cold boot that fails once it is routed, but whose VM is gone, leaves no route to its address.
#[tokio::test]
async fn an_undone_cold_boot_leaves_no_route() {
    let h = Host::new("wvt-undone", "");
    h.run_unrouted().await;
    register_routes(&*h.plat().await, &h.routing, &h.domains, h.id, &h.ip)
        .await
        .unwrap();
    let vm = h.plat().await.vms.remove(h.id);
    undo_cold_boot(h.id, &h.platform, &h.routing).await;
    assert!(h.routing.read().await.is_empty());
    assert_eq!(h.state().await, Some(VmLifecycle::Waking), "the caller's");
    vm.unwrap().stop().await.unwrap();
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
