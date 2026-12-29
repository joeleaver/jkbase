//! `DELETE /projects/{id}` must never free a project id while any of its state survives.
//! Project ids are a GLOBAL first-come slug namespace, so state left behind by a half-failed
//! delete would be inherited by the next tenant to register the slug. The invariants:
//!   1. A cleanup step that fails leaves the id tombstoned: unregistrable by anyone.
//!   2. A retry that succeeds clears the tombstone, and only then is the id free.
//!   3. A delete whose cleanup succeeds frees the id at once, with nothing inherited.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use jkbase_common::logs::LogLine;
use jkbase_common::vm_role::{VmRole, vm_id};
use jkbase_control::api::{
    AppState, HookFuture, ObjectStoreHooks, SlowUsage, retry_pending_project_deletes, router,
};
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
    spawn_with(tag, None).await
}

async fn spawn_with(tag: &str, objectstore: Option<Arc<dyn ObjectStoreHooks>>) -> Harness {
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
    state.objectstore = objectstore;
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

    let map = br#"{"entries":[{"bucket":"assets","prefix":"","class":"public"}]}"#;
    let map = jkbase_common::config::AccessMap::from_sidecar(map).unwrap();
    let mut project = h.store.get_project("app").unwrap().unwrap();
    h.store.stage_access(&project, 1, &map).unwrap();
    project.current_version = Some(1);
    h.store.update_project(&project).unwrap();
    h.store.commit_access(&project, 1).unwrap();
    assert_eq!(h.store.project_access_map("app").unwrap(), map);

    assert_eq!(delete(&h, &h.owner, "app").await, 204);
    assert!(h.store.get_project_tombstone("app").unwrap().is_none());
    assert!(
        h.store.access_map_row("app").unwrap().is_none(),
        "access map purged"
    );
    assert!(
        h.store.project_slow_set("app").unwrap().is_empty(),
        "slow set purged"
    );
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

/// Usage rows and logs are keyed by VM id, and a project has a VM id per role. A delete takes
/// all of them, a repeat of a failed one included, and none of another project's.
#[tokio::test]
async fn delete_takes_every_vm_roles_usage_and_logs() {
    let h = spawn("vm-roles").await;
    assert_eq!(create(&h, &h.owner, "app").await, 201);
    // Another project, which the delete must not touch.
    assert_eq!(create(&h, &h.other, "app-db").await, 201);

    let logs = &h.state.log_store;
    let line = LogLine {
        server: "s".into(),
        stream: "stdout".into(),
        line: "tenant-1 output".into(),
        timestamp: 0,
        seq: 0,
    };
    let vms: Vec<String> = VmRole::ALL.iter().map(|r| vm_id("app", *r)).collect();
    for id in vms.iter().map(String::as_str).chain(["app-db"]) {
        logs.append(id, std::slice::from_ref(&line)).unwrap();
        h.store.add_usage(id, 3600, 7, 7, 7, 0, 60).unwrap();
    }
    let kept = |id: &str| {
        (
            logs.read(id, 10, None, None).unwrap().len(),
            h.store.sum_month_to_date(id, 0).unwrap().cpu_jiffies,
        )
    };
    for id in &vms {
        assert_eq!(kept(id), (1, 7), "{id} has its own logs and usage");
    }

    h.teardown_fails.store(true, Ordering::SeqCst);
    assert_eq!(delete(&h, &h.owner, "app").await, 202);
    // What a VM still up writes after the failed pass is the retry's to remove.
    for id in &vms {
        assert_eq!(kept(id), (0, 0), "{id} after the failed delete");
        logs.append(id, std::slice::from_ref(&line)).unwrap();
        h.store.add_usage(id, 3600, 7, 7, 7, 0, 60).unwrap();
    }
    h.teardown_fails.store(false, Ordering::SeqCst);
    assert_eq!(retry_pending_project_deletes(&h.state).await, 0);
    for id in &vms {
        assert_eq!(kept(id), (0, 0), "{id} after delete");
    }

    assert_eq!(create(&h, &h.other, "app").await, 201);
    for id in &vms {
        assert_eq!(kept(id), (0, 0), "{id} under its next owner");
    }
    assert_eq!(kept("app-db"), (1, 7));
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

/// A stand-in object-store service: records each release (id, owner) and fails it while
/// `fails` is set, keeping the root, as the real one does when the handover can't complete.
#[derive(Default)]
struct FakeObjectStore {
    fails: AtomicBool,
    releases: std::sync::Mutex<Vec<(String, Option<String>)>>,
    evictions: std::sync::Mutex<Vec<String>>,
    data_dir: std::sync::OnceLock<std::path::PathBuf>,
}

impl ObjectStoreHooks for FakeObjectStore {
    fn evict(&self, project_id: &str) {
        self.evictions.lock().unwrap().push(project_id.to_string());
    }

    fn release_root<'a>(
        &'a self,
        project_id: &'a str,
        tenant_id: Option<&'a str>,
    ) -> HookFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.releases
                .lock()
                .unwrap()
                .push((project_id.to_string(), tenant_id.map(str::to_string)));
            if self.fails.load(Ordering::SeqCst) {
                return Err("remote-delete queue unavailable".to_string());
            }
            let root = self
                .data_dir
                .get()
                .unwrap()
                .join("objectstore")
                .join(project_id);
            let _ = std::fs::remove_dir_all(root);
            Ok(())
        })
    }

    fn slow_usage<'a>(&'a self, _project_id: &'a str) -> HookFuture<'a, Result<SlowUsage, String>> {
        Box::pin(async { Ok(SlowUsage::default()) })
    }
}

#[tokio::test]
async fn a_failed_slow_tier_handover_keeps_the_root_and_the_tombstone() {
    let fake = Arc::new(FakeObjectStore::default());
    let h = spawn_with("handover", Some(fake.clone())).await;
    fake.data_dir.set(h.data_dir.clone()).unwrap();
    assert_eq!(create(&h, &h.owner, "app").await, 201);
    let obj = seed_state(&h);
    // The create itself purged once (a leftover root of an older delete), owner unknown.
    let before = fake.releases.lock().unwrap().len();
    let evicted = |fake: &FakeObjectStore| fake.evictions.lock().unwrap().len();
    let evicted_before = evicted(&fake);

    fake.fails.store(true, Ordering::SeqCst);
    assert_eq!(delete(&h, &h.owner, "app").await, 202);
    // The drained delete evicted the cached store.
    assert_eq!(evicted(&fake), evicted_before + 1);
    assert_eq!(fake.evictions.lock().unwrap().last().unwrap(), "app");
    // The root (the only list of its remote segments) is still there, and so is the id's
    // tombstone, naming the failed step.
    assert!(obj.exists());
    let tomb = h.store.get_project_tombstone("app").unwrap().unwrap();
    assert!(tomb.last_error.unwrap().contains("remote-delete queue"));
    assert_eq!(create(&h, &h.other, "app").await, 409);

    fake.fails.store(false, Ordering::SeqCst);
    assert_eq!(retry_pending_project_deletes(&h.state).await, 0);
    assert_eq!(evicted(&fake), evicted_before + 2, "the retry evicts again");
    assert!(!obj.exists());
    assert!(h.store.get_project_tombstone("app").unwrap().is_none());
    // Each pass charged the owner at delete (from the tombstone), never "nobody".
    let releases = fake.releases.lock().unwrap()[before..].to_vec();
    assert_eq!(releases.len(), 2);
    for (id, tenant) in &releases {
        assert_eq!((id.as_str(), tenant.as_deref()), ("app", Some("tenant-1")));
    }

    // The create-time purge goes through the service too; no row names an owner there.
    assert_eq!(create(&h, &h.other, "app").await, 201);
    let last = fake.releases.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last, ("app".to_string(), None));
}
