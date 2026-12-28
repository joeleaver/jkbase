//! Through the real router: `POST /me/token/replace` puts a new token in the place of the caller's,
//! and `POST /me/token` makes one more.

use std::sync::Arc;

use jkbase_control::api::{AppState, router};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::Store;
use serde_json::{Value, json};

struct Platform {
    api: String,
    _dir: tempfile::TempDir,
}

impl Platform {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let hosting = dir.path().join("data").join("hosting");
        std::fs::create_dir_all(&hosting).unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        let state = AppState::new(store, LogStore::new(dir.path().join("logs")), hosting);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let app = router(Arc::new(state), "jkbase.app".to_string());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self { api, _dir: dir }
    }

    async fn post(&self, token: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut req = reqwest::Client::new()
            .post(format!("{}{path}", self.api))
            .bearer_auth(token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or_default())
    }

    async fn token(&self, from: &str, path: &str, body: Option<Value>) -> String {
        let (status, body) = self.post(from, path, body).await;
        assert!((200..300).contains(&status), "{path}: {status} {body}");
        body["token"].as_str().unwrap().to_string()
    }

    async fn me(&self, token: &str) -> u16 {
        let req = reqwest::Client::new().get(format!("{}/me", self.api));
        req.bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }
}

#[tokio::test]
async fn only_the_callers_token_is_replaced() {
    let p = Platform::start().await;
    let account = json!({ "email": "a@example.com", "password": "long enough" });
    let first = p.token("", "/register", Some(account.clone())).await;
    let web = p.token("", "/login", Some(account)).await;
    // As older clients ask for one more: with and without a body.
    let ci = p.token(&first, "/me/token", Some(json!({}))).await;
    let phone = p.token(&first, "/me/token", None).await;

    let lost = p.token(&first, "/me/token/replace", None).await;
    assert_eq!(p.me(&first).await, 200, "the answer may have been lost");
    let new = p.token(&first, "/me/token/replace", None).await;
    assert_eq!(p.me(&lost).await, 401);
    assert_eq!(p.me(&first).await, 200);
    assert_eq!(p.me(&new).await, 200);
    assert_eq!(p.me(&first).await, 401);
    assert_eq!(p.post(&first, "/me/token/replace", None).await.0, 401);
    for other in [&web, &ci, &phone, &new] {
        assert_eq!(p.me(other).await, 200);
    }
}

#[tokio::test]
async fn replacing_needs_a_token() {
    let p = Platform::start().await;
    assert_eq!(
        p.post("jkb_nobodys", "/me/token/replace", None).await.0,
        401
    );
}

/// The token an account is made with, in the account's own transaction, is one like the others.
#[tokio::test]
async fn an_accounts_first_token_can_be_replaced() {
    let account = json!({ "email": "a@example.com", "password": "long enough" });
    for path in ["/init", "/register"] {
        let p = Platform::start().await;
        let first = p.token("", path, Some(account.clone())).await;
        let new = p.token(&first, "/me/token/replace", None).await;
        assert_eq!(
            p.me(&first).await,
            200,
            "{path}: the new one isn't used yet"
        );
        assert_eq!(p.me(&new).await, 200, "{path}");
        assert_eq!(p.me(&first).await, 401, "{path}");
        // And its replacement in turn.
        let newer = p.token(&new, "/me/token/replace", None).await;
        assert_eq!(p.me(&newer).await, 200, "{path}");
        assert_eq!(p.me(&new).await, 401, "{path}");
    }
}
