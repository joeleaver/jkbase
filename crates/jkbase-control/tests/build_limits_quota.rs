//! `POST /projects/{id}/quota` through the real router: a tenant — even the project's owner —
//! can't set its own build timeout or vCPUs (403, nothing written), whether or not the server
//! has an admin token; the admin can. The unit tests cover `check_build_limits`; this proves
//! the handler actually applies it before writing. The slow-tier limits follow the same rule.

use std::sync::Arc;
use std::time::Duration;

use jkbase_control::api::{router, AppState};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store};
use serde_json::json;

const ADMIN: &str = "admin-secret-for-this-test";

async fn serve(base: &std::path::Path, admin_token: Option<&str>) -> (std::net::SocketAddr, String, Store) {
    let _ = std::fs::remove_dir_all(base);
    let deploy_dir = base.join("data").join("hosting");
    std::fs::create_dir_all(&deploy_dir).unwrap();
    let store = Store::open(&base.join("db.redb")).unwrap();
    store
        .create_tenant(&auth::Tenant {
            id: "t".to_string(),
            email: "t@example.com".to_string(),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let token = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: "t".to_string(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&token).unwrap(),
            created_at: 1,
        })
        .unwrap();
    store
        .create_project(&Project {
            id: "app".to_string(),
            name: "app".to_string(),
            tenant_id: Some("t".to_string()),
            current_version: None,
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();

    let mut state = AppState::new(store.clone(), LogStore::new(base.join("logs")), deploy_dir);
    state.admin_token = admin_token.map(str::to_string);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.app".to_string());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service()).await.unwrap();
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        reqwest::get(format!("http://{addr}/health")),
    )
    .await
    .expect("server did not come up")
    .expect("health request failed");
    (addr, token, store)
}

async fn set_quota(
    addr: std::net::SocketAddr,
    token: &str,
    admin: Option<&str>,
    body: serde_json::Value,
) -> u16 {
    let mut req = reqwest::Client::new()
        .post(format!("http://{addr}/projects/app/quota"))
        .bearer_auth(token)
        .json(&body);
    if let Some(a) = admin {
        req = req.header("x-admin-token", a);
    }
    req.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn a_tenant_cannot_set_its_own_build_timeout_or_vcpus() {
    for admin_configured in [false, true] {
        let base = std::env::temp_dir().join(format!(
            "jkbase-build-limits-quota-{}-{admin_configured}",
            std::process::id()
        ));
        let (addr, token, store) =
            serve(&base, admin_configured.then_some(ADMIN)).await;
        let bodies = [
            json!({ "build_timeout_secs": 3600 }),
            json!({ "build_vcpus": 16 }),
            // Riding along with a cap a tenant MAY lower doesn't smuggle it through.
            json!({ "build_seconds_per_month": 60, "build_timeout_secs": 3600 }),
            // Nor does asking to clear it, or a wrong admin token.
            json!({ "build_vcpus": 0 }),
        ];
        for body in bodies {
            assert_eq!(set_quota(addr, &token, None, body.clone()).await, 403, "{body}");
            assert_eq!(
                set_quota(addr, &token, Some("not-the-admin-token"), body.clone()).await,
                403,
                "{body}"
            );
        }
        let q = store.get_quota("app").unwrap();
        assert_eq!((q.build_timeout_secs, q.build_vcpus), (None, None));
        assert_ne!(q.build_seconds_per_month, 60, "a refused body writes nothing");

        if admin_configured {
            let body = json!({ "build_timeout_secs": 3600, "build_vcpus": 8 });
            assert_eq!(set_quota(addr, &token, Some(ADMIN), body).await, 200);
            let q = store.get_quota("app").unwrap();
            assert_eq!((q.build_timeout_secs, q.build_vcpus), (Some(3600), Some(8)));
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}

async fn set_offsite(
    addr: std::net::SocketAddr,
    token: &str,
    project: &str,
    admin: Option<&str>,
    body: serde_json::Value,
) -> u16 {
    let mut req = reqwest::Client::new()
        .put(format!("http://{addr}/projects/{project}/offsite-backup"))
        .bearer_auth(token)
        .json(&body);
    if let Some(a) = admin {
        req = req.header("x-admin-token", a);
    }
    req.send().await.unwrap().status().as_u16()
}

/// The billed off-host backup opt-in is the operator's to set, never the owner's.
#[tokio::test]
async fn only_the_operator_sets_the_offsite_backup_opt_in() {
    for admin_configured in [false, true] {
        let base = std::env::temp_dir().join(format!(
            "jkbase-offsite-opt-in-{}-{admin_configured}",
            std::process::id()
        ));
        let (addr, token, store) = serve(&base, admin_configured.then_some(ADMIN)).await;
        let on = json!({ "enabled": true });
        assert_eq!(set_offsite(addr, &token, "app", None, on.clone()).await, 404);
        assert_eq!(set_offsite(addr, &token, "app", Some("wrong"), on.clone()).await, 404);
        assert!(!store.get_project("app").unwrap().unwrap().offsite_backup);
        if admin_configured {
            assert_eq!(set_offsite(addr, &token, "app", Some(ADMIN), on.clone()).await, 200);
            assert!(store.get_project("app").unwrap().unwrap().offsite_backup);
            assert_eq!(set_offsite(addr, &token, "app", Some(ADMIN), on.clone()).await, 200);
            let off = json!({ "enabled": false });
            assert_eq!(set_offsite(addr, &token, "app", Some(ADMIN), off).await, 200);
            assert!(!store.get_project("app").unwrap().unwrap().offsite_backup);
            assert_eq!(set_offsite(addr, &token, "nope", Some(ADMIN), on.clone()).await, 404);
            let typo = json!({ "enable": true });
            assert_eq!(set_offsite(addr, &token, "app", Some(ADMIN), typo).await, 422);
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[tokio::test]
async fn a_tenant_cannot_grant_itself_the_slow_tier() {
    let base = std::env::temp_dir().join(format!("jkbase-slow-quota-{}", std::process::id()));
    let (addr, token, store) = serve(&base, Some(ADMIN)).await;
    for body in [
        json!({ "slow_storage_bytes_max": 1u64 << 40 }),
        json!({ "slow_read_bytes_per_month": 1u64 << 40 }),
        json!({ "max_buckets": 5, "slow_storage_bytes_max": 1 }),
        json!({ "slow_storage_bytes_max": 0 }),
    ] {
        assert_eq!(set_quota(addr, &token, None, body.clone()).await, 403, "{body}");
    }
    let q = store.get_quota("app").unwrap();
    assert_eq!((q.slow_storage_bytes_max, q.slow_read_bytes_per_month), (0, 0), "off by default");
    assert_ne!(q.max_buckets, 5, "a refused body writes nothing");

    let body = json!({ "slow_storage_bytes_max": 1u64 << 30, "slow_read_bytes_per_month": 1u64 << 29 });
    assert_eq!(set_quota(addr, &token, Some(ADMIN), body).await, 200);
    let q = store.get_quota("app").unwrap();
    assert_eq!((q.slow_storage_bytes_max, q.slow_read_bytes_per_month), (1 << 30, 1 << 29));
    // A tenant write of another cap leaves the grant alone; the GET reports it.
    assert_eq!(set_quota(addr, &token, None, json!({ "max_buckets": 5 })).await, 200);
    let got: serde_json::Value = reqwest::Client::new()
        .get(format!("http://{addr}/projects/app/quota"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["slow_storage_bytes_max"], 1u64 << 30);
    assert_eq!(got["slow_read_bytes_per_month"], 1u64 << 29);
    let _ = std::fs::remove_dir_all(&base);
}
