//! The routing maps follow the domain table, in whatever order the requests that change it end.

use super::domain_routing::{activate_domain, deactivate_host};
use super::{AppState, DomainKind, DomainRecord, DomainStatus, project_delete};
use crate::logstore::LogStore;
use crate::store::{Project, ProjectState, Store};
use jkbase_common::routing::vm_key;

const HOST: &str = "app.example.com";

fn row(id: &str) -> DomainRecord {
    DomainRecord {
        host: HOST.into(),
        project_id: id.into(),
        tenant_id: id.into(),
        site: None,
        kind: DomainKind::Custom,
        status: DomainStatus::Active,
        token: String::new(),
        created_at: 0,
        acme_delegation: None,
    }
}

/// `a` and `b` run.
async fn state(dir: &std::path::Path) -> AppState {
    let store = Store::open(&dir.join("db.redb")).unwrap();
    let mut state = AppState::new(store, LogStore::new(dir.join("logs")), dir.join("hosting"));
    state.domain_map = Some(Default::default());
    state.routing_table = Some(Default::default());
    let mut table = state.routing_table.as_ref().unwrap().write().await;
    table.extend([("a", "192.0.2.1"), ("b", "192.0.2.2")].map(|(k, v)| (vm_key(k), v.into())));
    drop(table);
    state
}

/// The project that has `HOST`, and its route.
async fn served(state: &AppState) -> (Option<String>, Option<String>) {
    let map = state.domain_map.as_ref().unwrap().read().await;
    let table = state.routing_table.as_ref().unwrap().read().await;
    let owner = map.get(HOST).map(|t| t.project_id.clone());
    (owner, table.get(HOST).cloned())
}

#[tokio::test]
async fn a_late_removal_leaves_the_next_owners_host() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path()).await;
    state.store.claim_domain(&row("a")).unwrap();
    activate_domain(&state, &row("a")).await;
    assert_eq!(
        served(&state).await,
        (Some("a".into()), Some("192.0.2.1".into()))
    );
    // a's request has removed the row and is about to clear the maps.
    state.store.remove_domain(HOST).unwrap();
    state.store.claim_domain(&row("b")).unwrap();
    activate_domain(&state, &row("b")).await;
    deactivate_host(&state, HOST).await;
    assert_eq!(
        served(&state).await,
        (Some("b".into()), Some("192.0.2.2".into()))
    );
}

#[tokio::test]
async fn a_late_activation_brings_nothing_back() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path()).await;
    // The row was claimed and, by a delete of the project, removed again.
    deactivate_host(&state, HOST).await;
    activate_domain(&state, &row("a")).await;
    assert_eq!(served(&state).await, (None, None));
}

/// `a`, asleep, gave up its primary host, and `b` took it: the host `a` leads to b's VM.
#[tokio::test]
async fn a_host_never_gets_the_route_of_another_projects_vm() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path()).await;
    let routes = state.routing_table.as_ref().unwrap();
    routes.write().await.remove(&vm_key("a"));
    let taken = DomainRecord {
        host: "a".into(),
        ..row("b")
    };
    state.store.claim_domain(&taken).unwrap();
    activate_domain(&state, &taken).await;
    state.store.claim_domain(&row("a")).unwrap();
    activate_domain(&state, &row("a")).await;
    assert_eq!(served(&state).await, (Some("a".into()), None));
}

/// A host claimed anew leads to its project's VM, or to none while that sleeps: never on to the VM of
/// whoever had it.
#[tokio::test]
async fn a_claimed_host_leads_to_its_projects_vm_or_none() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path()).await;
    let routes = state.routing_table.as_ref().unwrap();
    routes.write().await.remove(&vm_key("b"));
    for host in [HOST, "b"] {
        routes.write().await.insert(host.into(), "192.0.2.1".into());
    }
    state.store.claim_domain(&row("b")).unwrap();
    activate_domain(&state, &row("b")).await;
    assert_eq!(served(&state).await, (Some("b".into()), None));
    let ip = "192.0.2.2".to_string();
    routes.write().await.insert(vm_key("b"), ip.clone());
    activate_domain(&state, &row("b")).await;
    assert_eq!(served(&state).await, (Some("b".into()), Some(ip)));
}

/// A route left behind would lead a recreated project to whoever has the address by then.
#[tokio::test]
async fn a_deleted_projects_vm_has_no_route_left() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    let project = Project {
        id: "app".into(),
        name: "app".into(),
        tenant_id: Some("t".into()),
        current_version: None,
        state: ProjectState::Active,
        vm_ip: None,
        domains: vec![],
        generation: None,
        offsite_backup: false,
    };
    store.create_project(&project).unwrap();
    store.tombstone_project("app").unwrap().unwrap();
    let logs = LogStore::new(dir.path().join("logs"));
    let mut state = AppState::new(store, logs, dir.path().join("hosting"));
    let routes = super::RoutingTable::default();
    state.routing_table = Some(routes.clone());
    for (key, ip) in [(vm_key("app"), "ip-a"), (vm_key("b"), "ip-b")] {
        routes.write().await.insert(key, ip.into());
    }
    project_delete::finish_project_delete(&state, "app").await;
    let routes = routes.read().await;
    assert_eq!(routes.keys().collect::<Vec<_>>(), [&vm_key("b")]);
}
