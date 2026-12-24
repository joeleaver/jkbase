//! The routing maps follow the domain table, in whatever order the requests that change it end.

use super::domain_routing::{activate_domain, deactivate_host};
use super::{AppState, DomainKind, DomainRecord, DomainStatus};
use crate::logstore::LogStore;
use crate::store::Store;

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
    table.extend([("a", "192.0.2.1"), ("b", "192.0.2.2")].map(|(k, v)| (k.into(), v.into())));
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

/// `a` gave up its primary host, and `b` took it: the key `a` leads to b's VM.
#[tokio::test]
async fn a_host_never_gets_the_route_of_another_projects_vm() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path()).await;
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
