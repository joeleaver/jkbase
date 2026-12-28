//! Through the real router: how many projects an account may have, who may change that, and how fast
//! accounts may be made.

use std::sync::Arc;

use jkbase_control::api::{AppState, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store};
use serde_json::{Value, json};

const ADMIN: &str = "admin-secret-for-this-test";

struct Platform {
    api: String,
    store: Store,
    _dir: tempfile::TempDir,
}

/// A request's token, the address the proxy names, and the admin token.
#[derive(Clone, Copy, Default)]
struct As<'a> {
    token: &'a str,
    address: Option<&'a str>,
    admin: bool,
}

impl Platform {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let hosting = dir.path().join("data").join("hosting");
        std::fs::create_dir_all(&hosting).unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        let logs = LogStore::new(dir.path().join("logs"));
        let mut state = AppState::new(store.clone(), logs, hosting);
        state.admin_token = Some(ADMIN.to_string());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let app = router(Arc::new(state), "jkbase.app".to_string());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            api,
            store,
            _dir: dir,
        }
    }

    /// An account with the projects `{id}-0..projects`; its token.
    fn account(&self, id: &str, projects: u32) -> String {
        let tenant = auth::Tenant {
            id: id.to_string(),
            email: format!("{id}@example.com"),
            password_hash: None,
            created_at: 1,
        };
        self.store.create_tenant(&tenant).unwrap();
        let token = auth::generate_token();
        self.store
            .save_api_token(&ApiToken {
                id: auth::generate_id(),
                tenant_id: id.to_string(),
                name: "default".to_string(),
                token_hash: auth::hash_token(&token).unwrap(),
                created_at: 1,
            })
            .unwrap();
        self.store
            .update_tenant_quota(id, |mut q| {
                q.projects_max = projects;
                q
            })
            .unwrap();
        for n in 0..projects {
            self.store
                .create_project(&Project {
                    id: format!("{id}-{n}"),
                    name: format!("{id}-{n}"),
                    tenant_id: Some(id.to_string()),
                    current_version: None,
                    state: ProjectState::Stopped,
                    vm_ip: None,
                    domains: vec![],
                    generation: None,
                })
                .unwrap();
        }
        self.store.remove_tenant_quota(id).unwrap();
        token
    }

    async fn send(
        &self,
        caller: As<'_>,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, reqwest::header::HeaderMap, Value) {
        let mut req = reqwest::Client::new()
            .request(method, format!("{}{path}", self.api))
            .bearer_auth(caller.token);
        if let Some(a) = caller.address {
            req = req.header("x-real-ip", a);
        }
        if caller.admin {
            req = req.header("x-admin-token", ADMIN);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
        (status, headers, resp.json().await.unwrap_or_default())
    }

    async fn post(&self, caller: As<'_>, path: &str, body: Value) -> (u16, Value) {
        let (status, _, body) = self
            .send(caller, reqwest::Method::POST, path, Some(body))
            .await;
        (status, body)
    }

    async fn get(&self, caller: As<'_>, path: &str) -> (u16, Value) {
        let (status, _, body) = self.send(caller, reqwest::Method::GET, path, None).await;
        (status, body)
    }
}

fn by(token: &str) -> As<'_> {
    As {
        token,
        ..As::default()
    }
}

#[tokio::test]
async fn at_the_limit_a_create_says_so_and_leaves_the_name_free() {
    let p = Platform::start().await;
    let t = p.account("t", 19);
    assert_eq!(
        p.post(by(&t), "/projects", json!({"name": "last"})).await.0,
        201
    );
    let (status, body) = p.post(by(&t), "/projects", json!({"name": "more"})).await;
    assert_eq!(status, 402);
    assert_eq!(body["code"], "project_limit");
    assert_eq!(
        (&body["projects"], &body["projects_max"]),
        (&json!(20), &json!(20))
    );
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("20 projects") && error.contains("limit is 20"),
        "{error}"
    );
    let (_, me) = p.get(by(&t), "/me").await;
    assert_eq!(
        me["projects"],
        json!({"count": 20, "deleting": 0, "max": 20})
    );

    // Room again after a delete; and the name refused above was never held.
    let (status, _, _) = p
        .send(by(&t), reqwest::Method::DELETE, "/projects/last", None)
        .await;
    assert!((200..300).contains(&status), "{status}");
    assert_eq!(
        p.post(by(&t), "/projects", json!({"name": "more"})).await.0,
        201
    );
}

/// Those refused past the first check let go of the name they had claimed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creates_at_once_share_the_last_place_and_hold_no_names() {
    let p = Arc::new(Platform::start().await);
    let t = p.account("t", 19);
    let creates: Vec<_> = (0..8)
        .map(|n| {
            let (p, t) = (p.clone(), t.clone());
            let body = json!({ "name": format!("race-{n}") });
            tokio::spawn(async move { p.post(by(&t), "/projects", body).await.0 })
        })
        .collect();
    let mut made = 0;
    for (n, create) in creates.into_iter().enumerate() {
        let status = create.await.unwrap();
        let held = p.store.get_domain(&format!("race-{n}")).unwrap().is_some();
        assert_eq!(held, status == 201, "race-{n}: {status}");
        assert!(status == 201 || status == 402, "race-{n}: {status}");
        made += usize::from(status == 201);
    }
    assert_eq!(made, 1);
}

#[tokio::test]
async fn an_account_over_the_limit_keeps_what_it_has() {
    let p = Platform::start().await;
    let t = p.account("t", 26);
    let (_, list) = p.get(by(&t), "/projects").await;
    assert_eq!(list.as_array().unwrap().len(), 26);
    // What a deploy starts with, on its newest project.
    let quota = p
        .post(by(&t), "/projects/t-25/quota", json!({"max_buckets": 5}))
        .await;
    assert_eq!(quota.0, 200);
    assert_eq!(
        p.post(by(&t), "/projects", json!({"name": "more"})).await.0,
        402
    );

    let admin = As {
        admin: true,
        ..by(&t)
    };
    let (status, q) = p
        .post(admin, "/tenants/t/quota", json!({"projects_max": 27}))
        .await;
    assert_eq!(
        (status, &q["projects_max"], &q["projects"]),
        (200, &json!(27), &json!(26))
    );
    assert_eq!(
        p.post(by(&t), "/projects", json!({"name": "more"})).await.0,
        201
    );
    assert_eq!(
        p.post(by(&t), "/projects", json!({"name": "again"}))
            .await
            .0,
        402
    );
}

#[tokio::test]
async fn only_an_admin_sets_how_many_projects() {
    let p = Platform::start().await;
    let (t, op) = (p.account("t", 0), p.account("op", 0));
    let url = "/tenants/t/quota";
    for n in [0, 5, 20, 1000] {
        assert_eq!(p.post(by(&t), url, json!({"projects_max": n})).await.0, 403);
    }
    // Riding along with a limit a tenant may lower: nothing of it is written.
    let both = json!({"warm_vm_max": 3, "projects_max": 21});
    assert_eq!(p.post(by(&t), url, both).await.0, 403);
    assert!(p.store.get_tenant_quota_override("t").unwrap().is_none());

    let admin = As {
        admin: true,
        ..by(&op)
    };
    let (status, q) = p.post(admin, url, json!({"projects_max": 40})).await;
    assert_eq!(
        (status, &q["projects"], &q["projects_deleting"]),
        (200, &json!(0), &json!(0))
    );
    // The warm limits as before: the tenant lowers them, can't raise them, and its grant stays.
    let (status, q) = p.post(by(&t), url, json!({"warm_vm_max": 3})).await;
    assert_eq!(
        (status, &q["warm_vm_max"], &q["projects_max"]),
        (200, &json!(3), &json!(40))
    );
    assert_eq!(q["warm_relay_max"], 256);
    let old_body = json!({"warm_vm_max": 99, "warm_relay_max": 9999});
    let (_, q) = p.post(by(&t), url, old_body).await;
    assert_eq!(
        (&q["warm_vm_max"], &q["warm_relay_max"]),
        (&json!(3), &json!(256))
    );

    assert_eq!(p.post(by(&t), url, json!({})).await.0, 400);
    assert_eq!(p.post(by(&t), url, json!({"project_max": 1})).await.0, 422);
    assert_eq!(p.post(by(&op), url, json!({"warm_vm_max": 1})).await.0, 404);
    assert_eq!(p.get(by(&op), url).await.0, 404);
    assert_eq!(p.get(admin, url).await.1["projects_max"], 40);
    assert_eq!(
        p.post(admin, "/tenants/nobody/quota", json!({"projects_max": 1}))
            .await
            .0,
        404
    );
}

#[tokio::test]
async fn an_address_makes_ten_accounts_an_hour_and_signing_in_goes_on() {
    let p = Platform::start().await;
    let from = |address| As {
        address: Some(address),
        ..As::default()
    };
    let new = |n: u32| json!({"email": format!("n{n}@example.com"), "password": "long enough"});
    for n in 0..10 {
        assert_eq!(p.post(from("192.0.2.1"), "/register", new(n)).await.0, 201);
        // Refused for its own reason, and not counted.
        assert_eq!(p.post(from("192.0.2.1"), "/register", new(0)).await.0, 409);
        let weak = json!({"email": "w@example.com", "password": "short"});
        assert_eq!(p.post(from("192.0.2.1"), "/register", weak).await.0, 400);
    }
    let (status, headers, body) = p
        .send(
            from("192.0.2.1"),
            reqwest::Method::POST,
            "/register",
            Some(new(10)),
        )
        .await;
    assert_eq!(status, 429);
    let wait: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((3000..=3600).contains(&wait), "{wait}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("from your network"),
        "{body}"
    );

    let (status, body) = p.post(from("192.0.2.1"), "/login", new(3)).await;
    assert_eq!(status, 200);
    assert_eq!(
        p.get(by(body["token"].as_str().unwrap()), "/me").await.0,
        200
    );
    assert_eq!(p.post(from("192.0.2.2"), "/register", new(10)).await.0, 201);
}

#[tokio::test]
async fn the_platform_makes_thirty_accounts_an_hour() {
    let p = Platform::start().await;
    for n in 0..30 {
        let made = auth::Tenant {
            id: format!("made-{n}"),
            email: format!("made-{n}@example.com"),
            password_hash: None,
            created_at: auth::timestamp(),
        };
        p.store.create_tenant(&made).unwrap();
    }
    let new = json!({"email": "n@example.com", "password": "long enough"});
    let (status, body) = p.post(As::default(), "/register", new).await;
    assert_eq!(status, 429);
    assert!(
        body["error"].as_str().unwrap().contains("on the platform"),
        "{body}"
    );
    assert_eq!(p.store.list_tenants().unwrap().len(), 30);
}
