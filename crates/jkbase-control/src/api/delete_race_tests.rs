//! The deploy lock's ownership re-check (`DeployLockGuard::try_acquire`): work that checked
//! "this is my project" BEFORE taking the lock — a deploy/rollback/build handler, or a git-push
//! rebuild drained after the lock freed — must not proceed once, by the time it holds the lock,
//! the project was deleted and its slug re-registered by another tenant.

use super::builds::{StartBuildError, start_build_job};
use super::{AppState, BuildOptions, DeployLockGuard, LockRefused};
use crate::logstore::LogStore;
use crate::store::{Project, ProjectState, Store};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn project(id: &str, tenant: &str) -> Project {
    Project {
        id: id.into(),
        name: id.into(),
        tenant_id: Some(tenant.into()),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: vec![],
        generation: None,
        offsite_backup: false,
    }
}

/// `tenant-1` owned `app` when its request was authorized; since then `app` was deleted and
/// re-registered by `tenant-2`. Returns the state and a counter of build-callback calls.
fn reregistered_by_another_tenant(tag: &str) -> (Arc<AppState>, Arc<AtomicUsize>) {
    let base = std::env::temp_dir().join(format!("jkbase-lockrace-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("data/hosting")).unwrap();
    let store = Store::open(&base.join("db.redb")).unwrap();
    store.create_project(&project("app", "tenant-1")).unwrap();
    store.tombstone_project("app").unwrap().unwrap();
    store.clear_project_tombstone("app").unwrap();
    store.create_project(&project("app", "tenant-2")).unwrap();

    let builds = Arc::new(AtomicUsize::new(0));
    let mut state = AppState::new(store, LogStore::new(base.join("logs")), base.join("data/hosting"));
    let counter = builds.clone();
    state.build_callback = Some(Arc::new(move |_ctx| {
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { anyhow::bail!("test stub") })
    }));
    (Arc::new(state), builds)
}

#[test]
fn the_lock_refuses_a_stale_owner_and_stays_free() {
    let (state, _) = reregistered_by_another_tenant("lock");
    assert!(matches!(
        DeployLockGuard::try_acquire(&state, "app", "tenant-1"),
        Err(LockRefused::Gone)
    ));
    // The refusal released the lock: the real owner can take it.
    assert!(DeployLockGuard::try_acquire(&state, "app", "tenant-2").is_ok());
}

#[tokio::test]
async fn a_stale_git_push_rebuild_never_builds_the_next_owners_project() {
    let (state, builds) = reregistered_by_another_tenant("build");
    // The drained git-push rebuild carries the tenant that pushed (tenant-1).
    let r = start_build_job(
        &state,
        "app",
        "tenant-1",
        Vec::new(),
        BuildOptions::default(),
    );
    assert!(matches!(r, Err(StartBuildError::Gone)));
    tokio::task::yield_now().await;
    assert_eq!(builds.load(Ordering::SeqCst), 0);
    assert!(state.store.list_builds("app").unwrap().is_empty());
}
