//! `DELETE /projects/{id}` must never free a project id while any of its state survives.
//! Project ids are a GLOBAL first-come slug namespace, so state left behind by a half-failed
//! delete would be inherited by the next tenant to register the slug. The invariants:
//!   1. A cleanup step that fails leaves the id tombstoned: unregistrable by anyone.
//!   2. A retry that succeeds clears the tombstone, and only then is the id free.
//!   3. A delete whose cleanup succeeds frees the id at once, with nothing inherited.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use jkbase_control::api::{AppState, retry_pending_project_deletes, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::Store;

struct Harness {
    addr: std::net::SocketAddr,
    owner: String,
    other: String,
    store: Store,
    state: Arc<AppState>,
    data_dir: std::path::PathBuf,
    /// While set, the server-side teardown fails (e.g. a data disk that can't be unlinked).
    teardown_fails: Arc<AtomicBool>,
    teardown_calls: Arc<AtomicUsize>,
}

fn add_tenant(store: &Store, id: &str) -> String {
    store
        .create_tenant(&auth::Tenant {
            id: id.to_string(),
            email: format!("{id}@example.com"),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let raw = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: id.to_string(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&raw).unwrap(),
            created_at: 1,
        })
        .unwrap();
    raw
}

async fn spawn(tag: &str) -> Harness {
    let mut base = std::env::temp_dir();
    base.push(format!("jkbase-projdel-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let store = Store::open(&base.join("db.redb")).unwrap();
    let logs = LogStore::new(base.join("logs"));
    let data_dir = base.join("data");
    let deploy_dir = data_dir.join("hosting");
    std::fs::create_dir_all(&deploy_dir).unwrap();

    let owner = add_tenant(&store, "tenant-1");
    let other = add_tenant(&store, "tenant-2");

    let teardown_fails = Arc::new(AtomicBool::new(false));
    let teardown_calls = Arc::new(AtomicUsize::new(0));
    let mut state = AppState::new(store.clone(), logs, deploy_dir);
    let (fails, calls) = (teardown_fails.clone(), teardown_calls.clone());
    state.teardown_callback = Some(Box::new(move |id: String| {
        let (fails, calls) = (fails.clone(), calls.clone());
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            if fails.load(Ordering::SeqCst) {
                anyhow::bail!("data disk {id}.img: device busy");
            }
            Ok(())
        })
    }));
    let state = Arc::new(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone(), "jkbase.app".to_string());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        reqwest::get(format!("http://{addr}/health")),
    )
    .await
    .expect("server did not come up")
    .expect("health request failed");

    Harness {
        addr,
        owner,
        other,
        store,
        state,
        data_dir,
        teardown_fails,
        teardown_calls,
    }
}

async fn create(h: &Harness, token: &str, name: &str) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(format!("http://{}/projects", h.addr))
        .bearer_auth(token)
        .json(&serde_json::json!({ "name": name }))
        .send()
        .await
        .unwrap()
        .status()
}

async fn delete(h: &Harness, token: &str, id: &str) -> reqwest::StatusCode {
    reqwest::Client::new()
        .delete(format!("http://{}/projects/{id}", h.addr))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
}

/// Give `app` the kind of per-id state a later owner must never see: a secret and an object.
fn seed_state(h: &Harness) -> std::path::PathBuf {
    h.store.set_secret("app", "DB_PASSWORD", "hunter2").unwrap();
    let obj = h.data_dir.join("objectstore").join("app").join("bucket");
    std::fs::create_dir_all(&obj).unwrap();
    std::fs::write(obj.join("private.txt"), b"tenant-1 data").unwrap();
    obj
}

#[tokio::test]
async fn failed_cleanup_keeps_the_id_unregistrable_until_a_retry_succeeds() {
    let h = spawn("fail-retry").await;
    assert_eq!(create(&h, &h.owner, "app").await, 201);
    let obj = seed_state(&h);

    h.teardown_fails.store(true, Ordering::SeqCst);
    // The project is gone for its owner, but part of the cleanup failed: 202, not 204.
    assert_eq!(delete(&h, &h.owner, "app").await, 202);
    assert!(h.store.get_project("app").unwrap().is_none());
    let tomb = h
        .store
        .get_project_tombstone("app")
        .unwrap()
        .expect("tombstoned");
    assert_eq!(tomb.failed_attempts, 1);
    assert!(tomb.last_error.unwrap().contains("device busy"));
    // Every other step still ran (credentials first).
    assert!(h.store.list_secrets("app").unwrap().is_empty());
    assert!(!obj.exists());

    // Nobody — not another tenant, not the old owner — can take the id while it's tombstoned,
    // and the answer is the ordinary "taken" one.
    assert_eq!(create(&h, &h.other, "app").await, 409);
    assert_eq!(create(&h, &h.owner, "app").await, 409);
    assert!(h.store.get_project("app").unwrap().is_none());

    // A retry that fails again keeps it, and counts the attempt.
    assert_eq!(retry_pending_project_deletes(&h.state).await, 1);
    let tomb = h.store.get_project_tombstone("app").unwrap().unwrap();
    assert_eq!(tomb.failed_attempts, 2);
    assert_eq!(create(&h, &h.other, "app").await, 409);

    // Once the failing step succeeds, the retry clears the tombstone and frees the id.
    h.teardown_fails.store(false, Ordering::SeqCst);
    assert_eq!(retry_pending_project_deletes(&h.state).await, 0);
    assert!(h.store.get_project_tombstone("app").unwrap().is_none());
    assert_eq!(h.teardown_calls.load(Ordering::SeqCst), 3);

    assert_eq!(create(&h, &h.other, "app").await, 201);
    let p = h.store.get_project("app").unwrap().unwrap();
    assert_eq!(p.tenant_id.as_deref(), Some("tenant-2"));
    assert!(h.store.list_secrets("app").unwrap().is_empty());
    // Nothing left to retry: the new project is never touched by the retry loop.
    assert_eq!(retry_pending_project_deletes(&h.state).await, 0);
    assert!(h.store.get_project("app").unwrap().is_some());
}

#[tokio::test]
async fn successful_delete_frees_the_id_with_nothing_inherited() {
    let h = spawn("success").await;
    assert_eq!(create(&h, &h.owner, "app").await, 201);
    let obj = seed_state(&h);
    let mut slow = std::collections::BTreeMap::new();
    slow.insert("archive".to_string(), vec![String::new()]);
    h.store
        .set_project_slow_set("app", &jkbase_common::config::SlowSet::new(slow).unwrap())
        .unwrap();

    assert_eq!(delete(&h, &h.owner, "app").await, 204);
    assert!(h.store.get_project_tombstone("app").unwrap().is_none());
    assert!(h.store.project_slow_set("app").unwrap().is_empty(), "slow set purged");
    assert_eq!(h.teardown_calls.load(Ordering::SeqCst), 1);
    // The DELETE itself reaped it — checked before the next create, whose own pre-registration
    // purge would otherwise mask a delete that left state behind.
    assert!(h.store.list_secrets("app").unwrap().is_empty());
    assert!(!obj.exists());
    assert!(!h.data_dir.join("objectstore").join("app").exists());

    assert_eq!(create(&h, &h.other, "app").await, 201);
    assert!(h.store.list_secrets("app").unwrap().is_empty());
    assert!(!obj.exists());
}

#[tokio::test]
async fn only_the_owner_can_delete_and_a_missing_project_is_404() {
    let h = spawn("authz").await;
    assert_eq!(create(&h, &h.owner, "app").await, 201);
    assert_eq!(delete(&h, &h.other, "app").await, 404);
    assert!(h.store.get_project("app").unwrap().is_some());
    assert!(h.store.get_project_tombstone("app").unwrap().is_none());
    assert_eq!(delete(&h, &h.owner, "ghost").await, 404);
    assert_eq!(h.teardown_calls.load(Ordering::SeqCst), 0);
}
