//! Wildcard domains through the public control API (`POST/GET/DELETE
//! /projects/{id}/domains`, `…/verify`), offline: DNS answers come from an in-memory
//! table via `AppState::dns_lookup`, and the cert manager is replaced by recorders.
//! Covers the tenant-hostile invariants: ownership proof on the base, the ACME CNAME
//! delegation (random, per-domain), cross-tenant verified-overlap refusal, the
//! fail-closed capability gate, and that removal drops route + cert.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jkbase_control::api::{AppState, CertState, DomainMap, WildcardSupport, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{
    AcmeOrderBudget, DomainKind, DomainRecord, DomainStatus, Project, ProjectState, Store,
    WildcardLimits,
};
use serde_json::{Value, json};

mod claim_and_verify;
mod tenant_conflicts;
mod limits_and_retries;
mod release_and_reclaim;

type Dns = Arc<Mutex<HashMap<(String, String), Vec<String>>>>;

/// Artificial DNS latency, to open the window between verify's read and its write.
static DNS_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Names whose lookups FAIL (SERVFAIL / resolver down) rather than answer. Per-name, so
/// tests running in parallel don't see each other's failures.
static DNS_FAILING: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Harness {
    addr: std::net::SocketAddr,
    /// Bearer tokens for tenant-1 (owns project `app`) and tenant-2 (owns `rival`).
    t1: String,
    t2: String,
    store: Store,
    dns: Dns,
    domain_map: DomainMap,
    cert_requests: Arc<Mutex<Vec<String>>>,
    cert_removed: Arc<Mutex<Vec<String>>>,
    certs: Arc<Mutex<HashMap<String, CertState>>>,
}

fn tenant_with_project(store: &Store, tenant: &str, project: &str) -> String {
    store
        .create_tenant(&auth::Tenant {
            id: tenant.to_string(),
            email: format!("{tenant}@example.com"),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let raw = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: tenant.to_string(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&raw).unwrap(),
            created_at: 1,
        })
        .unwrap();
    store
        .create_project(&Project {
            id: project.to_string(),
            name: project.to_string(),
            tenant_id: Some(tenant.to_string()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    raw
}

async fn spawn(tag: &str, support: WildcardSupport) -> Harness {
    spawn_with(tag, support, WildcardLimits::default()).await
}

async fn spawn_with(tag: &str, support: WildcardSupport, limits: WildcardLimits) -> Harness {
    let mut base = std::env::temp_dir();
    base.push(format!("jkbase-wildcard-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let store = Store::open(&base.join("db.redb")).unwrap();
    let t1 = tenant_with_project(&store, "tenant-1", "app");
    let t2 = tenant_with_project(&store, "tenant-2", "rival");

    let dns: Dns = Arc::default();
    let domain_map: DomainMap = Arc::default();
    let cert_requests: Arc<Mutex<Vec<String>>> = Arc::default();
    let cert_removed: Arc<Mutex<Vec<String>>> = Arc::default();
    let certs: Arc<Mutex<HashMap<String, CertState>>> = Arc::default();

    let mut state = AppState::new(
        store.clone(),
        LogStore::new(base.join("logs")),
        base.join("hosting"),
    );
    state.platform_domain = "jkbase.app".to_string();
    state.wildcard_support = support;
    state.wildcard_limits = limits;
    state.domain_map = Some(domain_map.clone());
    let d = dns.clone();
    state.dns_lookup = Arc::new(move |name, rtype| {
        if DNS_FAILING.lock().unwrap().contains(&name) {
            return Box::pin(async { Err(anyhow::anyhow!("SERVFAIL")) });
        }
        let answers = d
            .lock()
            .unwrap()
            .get(&(name, rtype.to_string()))
            .cloned()
            .unwrap_or_default();
        Box::pin(async move {
            let ms = DNS_DELAY_MS.load(std::sync::atomic::Ordering::SeqCst);
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            Ok(answers)
        })
    });
    let reqs = cert_requests.clone();
    state.cert_request = Some(Arc::new(move |h| reqs.lock().unwrap().push(h)));
    let c = certs.clone();
    state.cert_status = Some(Arc::new(move |h| {
        c.lock()
            .unwrap()
            .get(h)
            .copied()
            .unwrap_or(CertState::Missing)
    }));
    let rem = cert_removed.clone();
    state.cert_remove = Some(Arc::new(move |h| rem.lock().unwrap().push(h)));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.app".to_string());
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
        t1,
        t2,
        store,
        dns,
        domain_map,
        cert_requests,
        cert_removed,
        certs,
    }
}

impl Harness {
    async fn call(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut req = reqwest::Client::new()
            .request(method, format!("http://{}{path}", self.addr))
            .bearer_auth(token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let v = resp.json::<Value>().await.unwrap_or(Value::Null);
        (status, v)
    }

    async fn add(&self, token: &str, project: &str, domain: &str) -> (u16, Value) {
        self.call(
            token,
            reqwest::Method::POST,
            &format!("/projects/{project}/domains"),
            Some(json!({ "domain": domain })),
        )
        .await
    }

    async fn verify(&self, token: &str, project: &str, host: &str) -> (u16, Value) {
        self.call(
            token,
            reqwest::Method::POST,
            &format!("/projects/{project}/domains/{host}/verify"),
            None,
        )
        .await
    }

    fn publish(&self, name: &str, rtype: &str, data: &str) {
        self.dns
            .lock()
            .unwrap()
            .entry((name.to_string(), rtype.to_string()))
            .or_default()
            .push(data.to_string());
    }
}

fn dns01() -> WildcardSupport {
    WildcardSupport::Dns01 {
        zone: "_acme-delegation.jkbase.app".to_string(),
    }
}

/// Seed `host` as a VERIFIED record of tenant-2's project.
fn seed_active(h: &Harness, host: &str, kind: DomainKind) {
    h.store
        .claim_domain(&DomainRecord {
            host: host.to_string(),
            project_id: "rival".to_string(),
            tenant_id: "tenant-2".to_string(),
            site: None,
            kind,
            status: DomainStatus::Active,
            token: "jkb_t2".to_string(),
            created_at: 1,
            acme_delegation: None,
        })
        .unwrap();
}

impl Harness {
    async fn rm(&self, token: &str, project: &str, host: &str) -> (u16, Value) {
        self.call(
            token,
            reqwest::Method::DELETE,
            &format!("/projects/{project}/domains/{host}"),
            None,
        )
        .await
    }

    async fn list(&self, token: &str, project: &str, host: &str) -> Value {
        let (_, list) = self
            .call(
                token,
                reqwest::Method::GET,
                &format!("/projects/{project}/domains"),
                None,
            )
            .await;
        list.as_array()
            .unwrap()
            .iter()
            .find(|d| d["host"] == host)
            .cloned()
            .unwrap_or(Value::Null)
    }
}

impl Harness {
    /// Publish the TXT + ACME CNAME from an add/list response for `base`.
    fn publish_records(&self, v: &Value, base: &str) {
        self.publish(
            &format!("_jkbase-challenge.{base}"),
            "TXT",
            v["verification"]["value"].as_str().unwrap(),
        );
        self.publish(
            &format!("_acme-challenge.{base}"),
            "CNAME",
            v["acme_challenge"]["cname"].as_str().unwrap(),
        );
    }
}
