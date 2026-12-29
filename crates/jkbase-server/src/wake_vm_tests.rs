//! Wakes whose visitor leaves, meets another, or finds a VM that runs without a route.

use super::*;
use crate::vm_ops::TEARDOWN_WAIT;
use crate::vm_test_host::{AGENT, ATTACH, Guest, Host, until};
use crate::wake::wake_db_reach;
use jkbase_control::store::{DomainKind, DomainRecord, DomainStatus};
use jkbase_proxy::WakeError;
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

/// Firecracker's request to start the guest.
const START: &str = "/actions";

/// A [`Host`] with one app, and its guest.
struct App {
    h: Host,
    guest: Arc<Guest>,
    id: &'static str,
    ip: String,
}

impl App {
    /// Without an allocation, as a server start leaves a sleeping app whose snapshot it can't use. Its
    /// agent isn't up.
    async fn cold(id: &'static str, held: &[&'static str]) -> Self {
        let h = Host::new();
        let (guest, _disk) = h.sleeping(id, &[held, &[AGENT]].concat()).await;
        let alloc = h.plat().await.store.get_vm_allocation(id).unwrap();
        h.unallocate(id).await;
        h.plat().await.vm_states.remove(id);
        let ip = alloc.unwrap().ip;
        App { h, guest, id, ip }
    }

    /// Its VM runs, and its deploy or wake is over, but it has no route.
    async fn unrouted(id: &'static str) -> Self {
        let h = Host::new();
        let (guest, _disk) = h.sleeping(id, &[AGENT]).await;
        h.run_vm(id).await.dies_when_killed();
        h.unroute(id).await;
        let alloc = h.plat().await.store.get_vm_allocation(id).unwrap();
        let ip = alloc.unwrap().ip;
        App { h, guest, id, ip }
    }

    fn wake(&self) -> impl Future<Output = Result<String, WakeError>> + Send + 'static {
        self.h.wake(self.id)
    }

    async fn visitor_leaves(&self, what: &str, at: impl AsyncFnMut() -> bool) {
        self.h.visitor_leaves(self.id, what, at).await;
    }

    async fn runs(&self) -> bool {
        self.h.state(self.id).await == Some(VmLifecycle::Running)
    }

    async fn route(&self) -> Option<String> {
        route_of(&self.h.planes.routing, self.id).await
    }
}

async fn assert_up(a: &App, starts: usize) {
    assert_eq!(a.route().await.as_ref(), Some(&a.ip));
    assert_eq!(a.h.starts(), starts);
    let plat = a.h.plat().await;
    assert_eq!(plat.vm_states.get(a.id), Some(&VmLifecycle::Running));
    assert!(plat.vms.contains_key(a.id) && !plat.wake_failures.contains_key(a.id));
}

/// Nothing of the boot is left, and the next one starts over.
async fn assert_cleaned_up(a: &App) {
    until("the failure is on record", async || {
        a.h.plat().await.wake_failures.contains_key(a.id)
    })
    .await;
    a.h.free(a.id).await;
    a.h.assert_settled(a.id).await;
    let mut plat = a.h.plat().await;
    assert!(!plat.deploying.contains(a.id));
    assert!(plat.store.get_vm_allocation(a.id).unwrap().is_none());
    plat.wake_failures.clear();
}

/// The visitor leaves while Firecracker starts, before there is a VM to speak of.
#[tokio::test]
async fn a_cold_boot_finishes_without_its_visitor() {
    let a = App::cold("wvt-leaves-early", &[START]).await;
    a.guest.agent_up();
    a.visitor_leaves("start", async || a.guest.was_asked(START))
        .await;
    a.guest.let_go();
    until("routed", async || a.route().await.is_some()).await;
    assert_up(&a, 1).await;
}

/// The visitor leaves once the VM is `Running`, while its agent isn't up yet: it used to stay so, with
/// no route, and every later visit failed.
#[tokio::test]
async fn a_cold_boot_is_routed_without_its_visitor() {
    let a = App::cold("wvt-leaves-late", &[]).await;
    a.visitor_leaves("running", async || a.runs().await).await;
    a.guest.agent_up();
    until("routed", async || a.route().await.is_some()).await;
    assert_up(&a, 1).await;
    assert_eq!(a.wake().await.unwrap(), a.ip);
}

/// Whoever comes meanwhile waits for the boot that is at work, at either stage, and starts none.
#[tokio::test]
async fn a_second_visitor_joins_the_boot_the_first_left() {
    let a = App::cold("wvt-second", &[START]).await;
    a.visitor_leaves("start", async || a.guest.was_asked(START))
        .await;
    let second = tokio::spawn(a.wake());
    tokio::time::sleep(Duration::from_millis(300)).await;
    a.guest.let_go();
    until("running", async || a.runs().await).await;
    let third = tokio::spawn(a.wake());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!second.is_finished() && !third.is_finished());
    a.guest.agent_up();
    assert_eq!(second.await.unwrap().unwrap(), a.ip);
    assert_eq!(third.await.unwrap().unwrap(), a.ip);
    assert_up(&a, 1).await;
}

#[tokio::test]
async fn a_cold_boot_that_fails_without_its_visitor_leaves_nothing() {
    let a = App::cold("wvt-fails", &[START]).await;
    a.guest.broken.store(true, SeqCst);
    a.visitor_leaves("start", async || a.guest.was_asked(START))
        .await;
    a.guest.let_go();
    assert_cleaned_up(&a).await;

    a.guest.broken.store(false, SeqCst);
    a.guest.agent_up();
    assert_eq!(a.wake().await.unwrap(), a.ip);
    assert_up(&a, 2).await;
}

/// However often it fails, it has the one slot: they'd run out for everybody else.
#[tokio::test]
async fn a_cold_boot_that_keeps_failing_keeps_to_one_slot() {
    let a = App::cold("wvt-fails-on", &[]).await;
    a.guest.broken.store(true, SeqCst);
    for n in 1..=4 {
        assert!(a.wake().await.is_err());
        assert_cleaned_up(&a).await;
        assert_eq!(a.h.starts(), n);
        let plat = a.h.plat().await;
        let resting = plat.store.retired_slots(&plat.host_id).unwrap();
        assert_eq!(resting.len(), 1, "after {n}");
        assert_eq!(resting[0].alloc.ip, a.ip);
    }
}

/// The database's slot is taken with the app's. While the app comes up nobody wakes a database that
/// isn't there yet, and if it doesn't, the slot is given up.
#[tokio::test]
async fn a_new_databases_slot_waits_for_its_boot_or_goes() {
    let a = App::cold("wvt-db-slot", &[START]).await;
    let database = a.h.live(a.id).join("_database.json");
    std::fs::write(database, r#"{"tier":"dedicated"}"#).unwrap();
    {
        // One without disks yet.
        let mut plat = a.h.plat().await;
        let fresh = PlatformState::for_test(a.h.dir.path(), plat.store.clone());
        plat.data_disk = fresh.data_disk;
    }
    a.guest.broken.store(true, SeqCst);
    a.visitor_leaves("start", async || a.guest.was_asked(START))
        .await;
    let store = a.h.plat().await.store.clone();
    let db = "wvt-db-slot.db";
    assert!(store.get_vm_allocation(db).unwrap().is_some());
    let p = a.h.planes.clone();
    let reach = wake_db_reach(a.id, p.platform, p.routing, p.domains, p.shipper).await;
    let Err(WakeError::Unavailable(why)) = reach else {
        panic!("woken");
    };
    assert!(why.contains("isn't provisioned"), "{why}");

    a.guest.let_go();
    assert_cleaned_up(&a).await;
    assert!(store.get_vm_allocation(db).unwrap().is_none());
}

/// It fails after the VM is committed: the agent never answers.
#[tokio::test]
async fn a_committed_vm_whose_agent_never_answers_is_stopped() {
    let a = App::cold("wvt-silent", &[]).await;
    a.visitor_leaves("running", async || a.runs().await).await;
    assert_cleaned_up(&a).await;
}

/// A failed boot throttles the next, as any failed wake does.
#[tokio::test]
async fn a_failed_cold_boot_is_throttled() {
    let a = App::cold("wvt-throttled", &[]).await;
    a.guest.broken.store(true, SeqCst);
    let first = a.wake().await;
    assert!(matches!(first, Err(WakeError::Unavailable(_))), "{first:?}");
    let next = a.wake().await;
    assert!(matches!(next, Err(WakeError::RateLimited(_))), "{next:?}");
    assert_eq!(a.h.starts(), 1);
}

#[tokio::test]
async fn a_running_vm_without_a_route_is_routed() {
    let a = App::unrouted("wvt-unrouted").await;
    a.guest.agent_up();
    // Two at once: one puts it right, the other waits.
    let (one, two) = tokio::join!(a.wake(), a.wake());
    assert_eq!((one.unwrap(), two.unwrap()), (a.ip.clone(), a.ip.clone()));
    assert_up(&a, 0).await;
}

/// Its agent doesn't answer until it is started again.
#[tokio::test]
async fn a_running_vm_without_a_route_that_is_silent_is_restarted() {
    let a = App::unrouted("wvt-unrouted-dead").await;
    let woken = tokio::spawn(a.wake());
    until("started again", async || a.h.starts() == 1).await;
    a.guest.agent_up();
    assert_eq!(woken.await.unwrap().unwrap(), a.ip);
    assert_up(&a, 1).await;
}

/// Without a handle nobody can tell whose agent answers at the address.
#[tokio::test]
async fn a_vm_that_is_not_ours_to_vouch_for_is_restarted_not_routed() {
    let a = App::unrouted("wvt-no-handle").await;
    a.guest.agent_up();
    let mut vm = a.h.plat().await.vms.remove(a.id).unwrap();
    assert_eq!(a.wake().await.unwrap(), a.ip);
    assert_up(&a, 1).await;
    vm.stop().await.unwrap();
}

/// A deploy between its commit and its route looks the same, and is left to finish.
#[tokio::test]
async fn a_deploy_at_work_is_not_repaired() {
    let a = App::unrouted("wvt-deploying").await;
    a.guest.agent_up();
    let deploy = a.h.plat().await.vm_locks.try_lock(a.id).unwrap();
    let visit = tokio::spawn(a.wake());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!visit.is_finished());
    assert_eq!(a.route().await, None);
    drop(deploy);
    // It ended without a route. The visitor, next in the queue, puts that right.
    assert_eq!(visit.await.unwrap().unwrap(), a.ip);
    assert_up(&a, 0).await;
}

#[tokio::test]
async fn a_deleted_projects_vm_is_not_routed() {
    let a = App::unrouted("wvt-deleted").await;
    a.guest.agent_up();
    let vm = {
        let plat = a.h.plat().await;
        plat.store.delete_project(a.id).unwrap();
        plat.vm_locks.try_lock(a.id).unwrap()
    };
    boot_vm(&vm, &a.h.planes, None).await.unwrap_err();
    assert_eq!(a.route().await, None);
    assert!(a.runs().await, "for teardown");
}

/// A self-fence retires the VM without waiting for its lock: whoever answers there isn't vouched for.
#[tokio::test]
async fn a_fenced_vm_is_restarted_not_routed() {
    let a = App::unrouted("wvt-fenced").await;
    a.guest.agent_up();
    a.h.plat().await.vm_incarnations.retire(a.id);
    assert_eq!(a.wake().await.unwrap(), a.ip);
    assert_up(&a, 1).await;
}

/// The app gave its id's own label up and another tenant claimed it: neither gets the other's VM.
#[tokio::test]
async fn an_app_whose_label_is_another_projects_keeps_to_its_own_vm() {
    let a = App::cold("wvt-other-label", &[]).await;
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
        let plat = a.h.plat().await;
        for d in [host(a.id, "someone-else"), host("a.example.com", a.id)] {
            assert!(plat.store.claim_domain(&d).unwrap());
        }
    }
    let theirs = [(a.id, "192.0.2.9"), ("vm:someone-else", "192.0.2.9")];
    let theirs = theirs.map(|(k, ip)| (k.to_string(), ip.to_string()));
    a.h.planes.routing.write().await.extend(theirs.clone());

    a.guest.agent_up();
    let (first, second) = tokio::join!(a.wake(), a.wake());
    assert_eq!(
        (first.unwrap(), second.unwrap()),
        (a.ip.clone(), a.ip.clone())
    );
    assert_eq!(a.wake().await.unwrap(), a.ip);
    assert_up(&a, 1).await;
    {
        let routes = a.h.planes.routing.read().await;
        assert_eq!(routes[a.id], "192.0.2.9");
        assert_eq!(routes["a.example.com"], a.ip);
    }

    // Its VM goes, and only its own routes with it.
    a.h.unroute(a.id).await;
    assert_eq!(*a.h.planes.routing.read().await, theirs.into());
}

/// A cold boot that fails once it is routed, but whose VM is gone, leaves no route to its address.
#[tokio::test]
async fn an_undone_cold_boot_leaves_no_route() {
    let a = App::unrouted("wvt-undone").await;
    let vm = {
        let plat = a.h.plat().await;
        let generation = plat.store.project_generation(a.id).unwrap();
        let (routing, map) = (&a.h.planes.routing, &a.h.planes.domains);
        register_routes(&plat, routing, map, a.id, generation.as_deref(), &a.ip)
            .await
            .unwrap();
        plat.vm_locks.try_lock(a.id).unwrap()
    };
    let fc = a.h.plat().await.vms.remove(a.id);
    undo_cold_boot(&vm, &a.h.planes).await;
    assert!(a.h.planes.routing.read().await.is_empty());
    a.h.assert_settled(a.id).await;
    fc.unwrap().stop().await.unwrap();
}

/// A delete and a deploy wait for the cold boot, also past its commit, rather than working on its VM.
#[tokio::test]
async fn a_delete_and_a_deploy_wait_for_a_cold_boot() {
    let a = App::cold("wvt-excluded", &[]).await;
    a.visitor_leaves("running", async || a.runs().await).await;
    let deploy = tokio::spawn(a.h.deploy(a.id));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let teardown = tokio::spawn(a.h.teardown(a.id));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!deploy.is_finished() && !teardown.is_finished());
    assert!(a.h.plat().await.vms.contains_key(a.id));
    assert_eq!(a.h.starts(), 1);
    a.guest.agent_up();
    deploy.await.unwrap().unwrap();
    assert_eq!(a.h.starts(), 2);
    teardown.await.unwrap().unwrap();
    a.h.assert_gone(a.id).await;
    assert_eq!(a.route().await, None);
}

/// The visitor leaves while a deploy and another visitor queue for the lock its boot holds: each has its
/// turn, and the other visitor finds what the deploy booted.
#[tokio::test]
async fn a_visitor_that_leaves_doesnt_disturb_the_queue_behind_its_boot() {
    let a = App::cold("wvt-queue", &[START]).await;
    a.guest.agent_up();
    let first = tokio::spawn(a.wake());
    until("start", async || a.guest.was_asked(START)).await;
    let deploy = tokio::spawn(a.h.deploy(a.id));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second = tokio::spawn(a.wake());
    tokio::time::sleep(Duration::from_millis(300)).await;
    first.abort();
    assert!(first.await.is_err());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!deploy.is_finished() && !second.is_finished());
    assert_eq!(a.h.starts(), 1, "beside the boot");
    a.guest.let_go();
    deploy.await.unwrap().unwrap();
    assert_eq!(second.await.unwrap().unwrap(), a.ip);
    assert_up(&a, 2).await;
}

/// A delete behind a boot whose agent never comes up has its turn before it runs out of patience.
#[tokio::test]
async fn a_delete_outwaits_a_boot_that_is_stuck() {
    let a = App::cold("wvt-stuck", &[]).await;
    a.visitor_leaves("running", async || a.runs().await).await;
    a.h.plat().await.store.delete_project(a.id).unwrap();
    let asked = Instant::now();
    a.h.teardown(a.id).await.unwrap();
    assert!(asked.elapsed() < TEARDOWN_WAIT);
    a.h.assert_gone(a.id).await;
    let plat = a.h.plat().await;
    assert!(plat.store.get_vm_allocation(a.id).unwrap().is_none());
}

/// Who already waits for the VM a deploy boots is served by it: its start ends no visits.
#[tokio::test]
async fn a_deploy_keeps_the_visits_that_wait_for_its_vm() {
    let (h, id) = (Host::new(), "wvt-waits");
    let (_guest, disk) = h.sleeping(id, &[ATTACH]).await;
    h.unallocate(id).await;
    let ends = h.plat().await.vm_ends.clone();
    let before = ends.life(id);
    let deploy = tokio::spawn(h.wake(id));
    until("attach", async || disk.attaching.load(SeqCst)).await;
    assert!(before.has_stopped());
    let waiting = ends.life(id);
    disk.go.add_permits(1000);
    deploy.await.unwrap().unwrap();
    assert!(!waiting.has_stopped() && !waiting.over().is_cancelled());
}

/// A VM that boots without its snapshot doesn't know the connections the sleep left open.
#[tokio::test]
async fn a_cold_boot_ends_what_the_sleep_left_open() {
    let (h, id) = (Host::new(), "wvt-frozen");
    let _stand_ins = h.sleeping(id, &[]).await;
    let ends = h.plat().await.vm_ends.clone();
    let frozen = ends.life(id);
    ends.asleep(id);
    h.wake(id).await.unwrap();
    assert!(frozen.over().is_cancelled());
}
