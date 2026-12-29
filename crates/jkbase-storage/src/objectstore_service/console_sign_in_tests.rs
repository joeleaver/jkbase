//! Signing in to the storage console: the same tokens and the same gate as the control API.

use super::*;
use axum::Router;
use jkbase_control::api::{AppState, router};
use jkbase_control::auth::{self, ApiToken, Tenant};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store};
use tower::ServiceExt;

const HOME: &str = "192.0.2.1";
const ELSEWHERE: &str = "198.51.100.7";

struct Host {
    api: Router,
    console: Router,
    _dir: tempfile::TempDir,
}

/// The project "p" of an account with the token "old", which has no fingerprint, and another such
/// token nobody has.
fn host() -> Host {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    store
        .create_tenant(&Tenant {
            id: "t".into(),
            email: "t@example.com".into(),
            password_hash: None,
            created_at: 0,
        })
        .unwrap();
    for (id, token_hash) in [
        ("lost", "-".into()),
        ("old", auth::hash_token("old").unwrap()),
    ] {
        store
            .save_api_token(&ApiToken {
                id: id.into(),
                tenant_id: "t".into(),
                name: id.into(),
                token_hash,
                created_at: 0,
            })
            .unwrap();
    }
    store
        .create_project(&Project {
            id: "p".into(),
            name: "p".into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
        })
        .unwrap();
    let service = Arc::new(ObjectStoreService::new(
        dir.path().join("data"),
        store.clone(),
        "storage.test".into(),
        Default::default(),
    ));
    let logs = LogStore::new(dir.path().join("logs"));
    let state = AppState::new(store, logs, dir.path().join("hosting"));
    Host {
        api: router(Arc::new(state), "test".into()),
        console: service.into_router(),
        _dir: dir,
    }
}

async fn get(app: &Router, path: &str, from: &str, token: &str) -> Response {
    let req = Request::get(path)
        .header("x-real-ip", from)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

impl Host {
    async fn api(&self, from: &str, token: &str) -> Response {
        get(&self.api, "/me", from, token).await
    }

    async fn console(&self, from: &str, token: &str) -> Response {
        get(&self.console, "/_console/projects/p/buckets", from, token).await
    }
}

/// Wrong tokens until one is not checked.
async fn use_up(ask: impl AsyncFn(String) -> Response) {
    for i in 0..100 {
        if ask(format!("wrong-{i}")).await.status() != 401 {
            return;
        }
    }
    panic!("never refused");
}

/// Not checked, and says so as the console reads it.
async fn assert_not_now(r: Response) {
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry = r.headers()[header::RETRY_AFTER].to_str().unwrap();
    assert!(retry.parse::<u64>().unwrap() > 0);
    let body = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(body["error"].as_str().unwrap().contains("not checked"));
}

#[tokio::test]
async fn an_old_token_signs_in_and_is_found_by_fingerprint_from_then_on() {
    let h = host();
    assert_eq!(h.console(HOME, "wrong").await.status(), 401);
    assert_eq!(h.console(HOME, "old").await.status(), 200);
    // From where nothing may be scanned any more.
    use_up(async |wrong| h.console(HOME, &wrong).await).await;
    assert_eq!(h.console(HOME, "old").await.status(), 200);
}

#[tokio::test]
async fn failures_on_the_api_count_on_the_console() {
    let h = host();
    use_up(async |wrong| h.api(HOME, &wrong).await).await;
    assert_not_now(h.console(HOME, "old").await).await;
    // Found wrong there, so wrong here.
    assert_eq!(h.console(HOME, "wrong-0").await.status(), 401);
    assert_eq!(h.console(ELSEWHERE, "old").await.status(), 200);
}

#[tokio::test]
async fn failures_on_the_console_count_on_the_api() {
    let h = host();
    use_up(async |wrong| h.console(HOME, &wrong).await).await;
    assert_not_now(h.api(HOME, "old").await).await;
    assert_eq!(h.api(ELSEWHERE, "old").await.status(), 200);
}
