//! The tables against the rows they are written from, which others change meanwhile.

use super::*;
use crate::vm_test_host::{Host, StandIn, project};
use jkbase_control::store::{DomainKind, DomainRecord, DomainStatus};

const A: &str = "vmops-a";
const B: &str = "vmops-b";
const IP: &str = "192.0.2.7";

fn row(host: &str, id: &str) -> DomainRecord {
    DomainRecord {
        host: host.into(),
        project_id: id.into(),
        tenant_id: "t".into(),
        site: None,
        kind: DomainKind::Custom,
        status: DomainStatus::Active,
        token: String::new(),
        created_at: 0,
        acme_delegation: None,
    }
}

impl Host {
    async fn register(&self, id: &str, generation: Option<&str>) -> Result<()> {
        let (routing, map) = (&self.planes.routing, &self.planes.domains);
        register_routes(&*self.plat().await, routing, map, id, generation, IP).await
    }

    /// A VM that runs and isn't routed.
    async fn runs(&self, id: &str) -> StandIn {
        let child = self.run_vm(id).await;
        self.unroute(id).await;
        child
    }

    async fn generation(&self, id: &str) -> Option<String> {
        self.plat().await.store.project_generation(id).unwrap()
    }

    /// `host` as another writer left it in both tables.
    async fn serve(&self, host: &str, id: &str, ip: &str) {
        let (mut table, mut map) = (
            self.planes.routing.write().await,
            self.planes.domains.write().await,
        );
        table.insert(host.into(), ip.into());
        map.insert(host.into(), row(host, id).target());
    }

    async fn route(&self, host: &str) -> Option<String> {
        self.planes.routing.read().await.get(host).cloned()
    }

    async fn owner(&self, host: &str) -> Option<String> {
        let map = self.planes.domains.read().await;
        map.get(host).map(|t| t.project_id.clone())
    }
}

#[tokio::test]
async fn an_earlier_incarnation_registers_nothing() {
    let h = Host::new();
    let _child = h.runs(A).await;
    let old = h.generation(A).await;
    {
        let store = &h.plat().await.store;
        store.delete_project(A).unwrap();
        store.claim_domain(&row("a.example.com", A)).unwrap();
    }
    assert!(h.register(A, old.as_deref()).await.is_err());
    assert!(h.route(A).await.is_none() && h.owner(A).await.is_none());

    // Registered anew: its routes stay.
    let store = h.plat().await.store.clone();
    store.create_project(&project(A)).unwrap();
    h.serve(A, A, "192.0.2.9").await;
    assert!(h.register(A, old.as_deref()).await.is_err());
    assert!(h.register(A, None).await.is_err());
    assert_eq!(h.route(A).await.as_deref(), Some("192.0.2.9"));
    assert!(h.route("a.example.com").await.is_none());
    let new = h.generation(A).await;
    h.register(A, new.as_deref()).await.unwrap();
    for host in [A, "a.example.com"] {
        assert_eq!(h.route(host).await.as_deref(), Some(IP));
        assert_eq!(h.owner(host).await.as_deref(), Some(A));
    }
}

/// A fence kills the VM without waiting for its lock, which a deploy may hold until the agent answers.
#[tokio::test]
async fn a_vm_that_was_fenced_or_stopped_is_not_routed() {
    let h = Host::new();
    let generation = h.generation(A).await;
    assert!(h.register(A, generation.as_deref()).await.is_err());
    let _child = h.runs(A).await;
    h.plat().await.vm_incarnations.retire(A);
    assert!(h.register(A, generation.as_deref()).await.is_err());
    assert!(h.planes.routing.read().await.is_empty());
}

/// The host is given up while the registration waits for the tables: the row goes first, and its
/// removal from the tables queues behind the registration, or has just happened.
#[tokio::test]
async fn a_host_given_up_meanwhile_is_not_registered() {
    let h = Host::new();
    let _child = h.runs(A).await;
    let store = h.plat().await.store.clone();
    for host in ["gone.example.com", "moved.example.com", "kept.example.com"] {
        store.claim_domain(&row(host, A)).unwrap();
    }
    let generation = h.generation(A).await;
    let held = h.planes.domains.clone().write_owned().await;
    let (done, ()) = tokio::join!(h.register(A, generation.as_deref()), async {
        store.remove_domain("gone.example.com").unwrap();
        store.save_domain(&row("moved.example.com", B)).unwrap();
        drop(held);
    });
    done.unwrap();
    assert!(h.route("gone.example.com").await.is_none());
    assert!(h.owner("gone.example.com").await.is_none());
    assert!(h.route("moved.example.com").await.is_none());
    assert_eq!(h.route("kept.example.com").await.as_deref(), Some(IP));
}

/// A project may give up its primary host, and another one take it.
#[tokio::test]
async fn a_primary_host_that_another_project_took_stays_with_it() {
    let h = Host::new();
    let _child = h.runs(A).await;
    h.plat().await.store.claim_domain(&row(A, B)).unwrap();
    h.serve(A, B, "192.0.2.2").await;
    let generation = h.generation(A).await;
    h.register(A, generation.as_deref()).await.unwrap();
    assert_eq!(h.route(A).await.as_deref(), Some("192.0.2.2"));
    assert_eq!(h.owner(A).await.as_deref(), Some(B));
    // Nor is A's visitor sent there.
    std::fs::create_dir_all(h.live(A)).unwrap();
    assert_eq!(h.wake(A).await.unwrap(), IP);

    let h = Host::new();
    h.serve(A, B, "192.0.2.2").await;
    forget_project(&h.planes, A).await;
    assert_eq!(h.route(A).await.as_deref(), Some("192.0.2.2"));
    assert_eq!(h.owner(A).await.as_deref(), Some(B));
}

/// Its rows are gone by the teardown. A host that moved to another project is that one's.
#[tokio::test]
async fn a_teardown_takes_the_project_out_of_both_tables() {
    let h = Host::new();
    h.guest(A, &[]).await;
    let ip = h
        .plat()
        .await
        .store
        .get_vm_allocation(A)
        .unwrap()
        .unwrap()
        .ip;
    h.planes.routing.write().await.insert(vm_key(A), ip.clone());
    for host in [A, "a.example.com", "*.a.example.com"] {
        h.serve(host, A, &ip).await;
    }
    h.serve("moved.example.com", B, "192.0.2.2").await;
    // One that only the address tells.
    h.serve("stray.example.com", B, &ip).await;
    h.plat().await.store.delete_project(A).unwrap();
    h.teardown(A).await.unwrap();
    let table = h.planes.routing.read().await;
    assert_eq!(table.keys().collect::<Vec<_>>(), ["moved.example.com"]);
    let map = h.planes.domains.read().await;
    assert!(map.values().all(|t| t.project_id == B) && map.len() == 2);
}

/// A host whose row went or came while the VM fell asleep doesn't keep a route to it.
#[tokio::test]
async fn a_sleeping_vm_has_no_route_left() {
    let h = Host::new();
    h.guest(A, &[]).await;
    let ip = h
        .plat()
        .await
        .store
        .get_vm_allocation(A)
        .unwrap()
        .unwrap()
        .ip;
    h.planes.routing.write().await.insert(vm_key(A), ip.clone());
    h.serve(A, A, &ip).await;
    h.serve("new.example.com", A, &ip).await;
    // B took A's primary host.
    h.serve(B, B, "192.0.2.2").await;
    h.serve(A, B, "192.0.2.2").await;
    h.unroute(A).await;
    let table = h.planes.routing.read().await;
    assert!(table.values().all(|to| to == "192.0.2.2") && table.len() == 2);
    assert!(
        h.planes
            .domains
            .read()
            .await
            .contains_key("new.example.com")
    );
}

/// The UDP ingress of a project whose key another one has isn't sent to that one's VM.
#[tokio::test]
async fn l4_goes_by_the_projects_own_key_only() {
    let h = Host::new();
    let planes = &h.planes;
    let resolve = crate::l4_runtime::vm_ip_resolver(planes.routing.clone());
    // B took A's primary host.
    h.serve(A, B, "192.0.2.2").await;
    assert_eq!(resolve(A.into()).await, None);
    planes.routing.write().await.insert(vm_key(A), IP.into());
    assert_eq!(resolve(A.into()).await.as_deref(), Some(IP));
}
