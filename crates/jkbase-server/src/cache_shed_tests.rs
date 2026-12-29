//! Per-target build caches yield to object writes (design §2.3): a PUT refused for the storage
//! quota that fits without them sheds them and goes through; one that wouldn't fit anyway, or
//! is refused for another cap, leaves them be.

use crate::build_orchestrator::ProjectLayerCaches;
use crate::objectstore_service::ObjectStoreService;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Request as HttpRequest, StatusCode};
use axum::response::Response;
use jkbase_control::api::LayerCaches;
use jkbase_control::store::{DEFAULT_QUOTA, Store};
use jkbase_objectstore::sigv4;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tower::ServiceExt; // oneshot

const MIB: usize = 1 << 20;

struct Fixture {
    dir: PathBuf,
    app: Router,
    akid: String,
    secret: String,
    caches: PathBuf,
}

/// A project under an 8 MiB quota (its empty store's index takes ~1.5 MiB) holding 4 MiB of per-target caches (a Dockerfile layer cache
/// and a compile cache) and a language warm cache, with a bucket. `shed` wires the caches in.
async fn fixture(tag: &str, shed: bool, max_objects: Option<u64>) -> Fixture {
    let dir = tmp(tag);
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let mut q = DEFAULT_QUOTA;
    q.storage_bytes_max = 8 * MIB as u64;
    if let Some(n) = max_objects {
        q.max_objects = n;
    }
    store.set_quota("proj", &q).unwrap();
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let data = dir.join("data");
    let caches = data.join("buildcache").join("proj");
    std::fs::create_dir_all(&caches).unwrap();
    for (name, len) in [
        ("df-api-1.sealcap.img", 3 * MIB),
        ("cc-web-2.img", MIB),
        ("node.img", MIB / 2),
    ] {
        std::fs::write(caches.join(name), vec![7u8; len]).unwrap();
    }
    let layer_caches: Option<Arc<dyn LayerCaches>> = shed.then(|| {
        Arc::new(ProjectLayerCaches::new(data.clone(), Arc::default())) as Arc<dyn LayerCaches>
    });
    let svc = Arc::new(
        ObjectStoreService::new(data, store, "storage.test".to_string(), Default::default())
            .with_layer_caches(layer_caches),
    );
    let app = svc.into_router();
    let f = Fixture {
        dir,
        app,
        akid: a.access_key_id,
        secret: a.secret_key,
        caches,
    };
    assert_eq!(f.put("/bkt", "").await.0, StatusCode::OK);
    f
}

impl Fixture {
    async fn put(&self, path: &str, body: &str) -> (StatusCode, String) {
        let req = signed("PUT", path, &self.akid, &self.secret, body);
        status_body(self.app.clone().oneshot(req).await.unwrap()).await
    }

    fn has(&self, name: &str) -> bool {
        self.caches.join(name).exists()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn a_write_that_fits_without_the_caches_sheds_them_and_lands() {
    let body = "x".repeat(3 * MIB);
    // Unwired, the caches cost the write: the baseline the shed has to beat.
    let f = fixture("shed-off", false, None).await;
    let (st, b) = f.put("/bkt/o", &body).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{b}");
    assert!(b.contains("QuotaExceeded"), "{b}");
    drop(f);

    let f = fixture("shed-on", true, None).await;
    let (st, b) = f.put("/bkt/o", &body).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(!f.has("df-api-1.sealcap.img") && !f.has("cc-web-2.img"));
    assert!(
        f.has("node.img"),
        "language warm caches aren't per-target: they stay"
    );
    // The re-walk took the freed bytes in, and the write's own bytes count from here on.
    let (st, b) = f.put("/bkt/o2", &"x".repeat(MIB)).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) = f.put("/bkt/o3", &body).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{b}");
}

#[tokio::test]
async fn a_write_refused_anyway_keeps_the_caches() {
    // Over the cap even without the caches: shedding them would buy only a cold rebuild.
    let f = fixture("shed-futile", true, None).await;
    let (st, b) = f.put("/bkt/o", &"x".repeat(7 * MIB)).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{b}");
    assert!(f.has("df-api-1.sealcap.img") && f.has("cc-web-2.img"));
    drop(f);

    // Over the object count as well: the bytes would fit without the caches, the object never.
    let f = fixture("shed-count", true, Some(1)).await;
    assert_eq!(f.put("/bkt/a", "y").await.0, StatusCode::OK);
    let (st, b) = f.put("/bkt/o", &"x".repeat(3 * MIB)).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{b}");
    assert!(f.has("df-api-1.sealcap.img") && f.has("cc-web-2.img"));
    // An overwrite adds no object, so the count can't refuse it: that one sheds and lands.
    let (st, b) = f.put("/bkt/a", &"x".repeat(3 * MIB)).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(!f.has("df-api-1.sealcap.img") && !f.has("cc-web-2.img"));
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("jkb-objsvc-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn store_at(dir: &PathBuf) -> Store {
    std::fs::create_dir_all(dir).unwrap();
    Store::open(&dir.join("ctl.redb")).unwrap()
}

/// Insert a project owned by `tenant` (the storage service re-checks key ↔ current
/// project owner on every request, so tests must register the project).
fn mk_project(store: &Store, id: &str, tenant: &str) {
    use jkbase_control::store::{Project, ProjectState};
    store
        .create_project(&Project {
            id: id.to_string(),
            name: id.to_string(),
            tenant_id: Some(tenant.to_string()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
        })
        .unwrap();
}

/// Build a SigV4 header-signed request for the service's public host.
fn signed(method: &str, path: &str, akid: &str, secret: &str, body: &str) -> Request {
    let (auth, amzd) = sigv4::sign_header(
        method,
        "storage.test",
        path,
        &[],
        "UNSIGNED-PAYLOAD",
        akid,
        secret,
        "us-east-1",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    );
    HttpRequest::builder()
        .method(method)
        .uri(path)
        .header("host", "storage.test")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .header("content-length", body.len().to_string())
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn status_body(resp: Response) -> (StatusCode, String) {
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}
