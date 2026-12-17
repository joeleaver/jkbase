//! P0-BC-2: a project can't be deleted while a build job runs for it. `DELETE /projects/{id}`
//! answers 409 while the job holds the per-project deploy lock — and the job holds it through
//! the orchestrator's build-cache promotion — so a build can never write into `buildcache/{id}`
//! after the slug was purged and re-registered (design §6.2). The witness the orchestrator gets
//! reads held for exactly the job's life.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jkbase_control::api::{AppState, BuildContext, DeployLockWitness, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{BuildPhase, Project, ProjectState, Store};
use tokio::sync::Notify;

#[tokio::test]
async fn delete_is_refused_while_a_build_holds_the_lock_and_touches_nothing() {
    let base = std::env::temp_dir().join(format!("jkbase-del-during-build-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let store = Store::open(&base.join("db.redb")).unwrap();
    let deploy_dir = base.join("data").join("hosting");
    std::fs::create_dir_all(&deploy_dir).unwrap();

    let tenant_id = "tenant-1".to_string();
    store
        .create_tenant(&auth::Tenant {
            id: tenant_id.clone(),
            email: "t@example.com".to_string(),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let token = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: tenant_id.clone(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&token).unwrap(),
            created_at: 1,
        })
        .unwrap();
    store
        .create_project(&Project {
            id: "app".into(),
            name: "app".into(),
            tenant_id: Some(tenant_id),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    let generation = store.project_generation("app").unwrap().unwrap();
    // The project's warm cache, as a build would find it.
    let cache = base.join("data").join("buildcache").join("app");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("rust.sealcap.img"), b"warm").unwrap();
    std::fs::write(cache.join("rust.sealcap.meta"), b"{}").unwrap();

    // A build callback that parks until released, keeping the job (and its lock) alive.
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let witness: Arc<Mutex<Option<DeployLockWitness>>> = Arc::default();
    let teardowns = Arc::new(AtomicUsize::new(0));
    let mut state = AppState::new(store.clone(), LogStore::new(base.join("logs")), deploy_dir);
    {
        let (started, release, witness) = (started.clone(), release.clone(), witness.clone());
        state.build_callback = Some(Arc::new(move |ctx: BuildContext| {
            let (started, release, witness) = (started.clone(), release.clone(), witness.clone());
            Box::pin(async move {
                assert!(ctx.lock.is_held(), "the orchestrator runs under the deploy lock");
                *witness.lock().unwrap() = Some(ctx.lock.clone());
                started.notify_one();
                release.notified().await;
                anyhow::bail!("released by the test")
            })
        }));
    }
    {
        let teardowns = teardowns.clone();
        state.teardown_callback = Some(Box::new(move |_id: String| {
            teardowns.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }));
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.app".to_string());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service()).await.unwrap();
    });
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("http://{addr}/projects/app/build"))
        .bearer_auth(&token)
        .body(Vec::<u8>::new())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 202, "build accepted");
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("build job started");

    let resp = client
        .delete(format!("http://{addr}/projects/app"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409, "delete refused while the build holds the lock");
    assert_eq!(
        store.project_generation("app").unwrap().as_deref(),
        Some(generation.as_str()),
        "the project and its generation are untouched"
    );
    assert_eq!(std::fs::read(cache.join("rust.sealcap.img")).unwrap(), b"warm");
    assert!(cache.join("rust.sealcap.meta").exists(), "buildcache untouched");
    assert_eq!(teardowns.load(Ordering::SeqCst), 0, "no teardown ran");

    // Once the job ends, its witness reads unheld and the delete goes through.
    release.notify_one();
    let w = witness.lock().unwrap().clone().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while w.is_held() || store.get_build("app", 1).unwrap().unwrap().phase != BuildPhase::Failed {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("build job finished and released the lock");
    let resp = client
        .delete(format!("http://{addr}/projects/app"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204);
    assert_eq!(store.project_generation("app").unwrap(), None);
    assert_eq!(teardowns.load(Ordering::SeqCst), 1);
    let _ = std::fs::remove_dir_all(&base);
}
