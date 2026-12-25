use super::request::now_secs;
use super::*;
use axum::body::{Body, to_bytes};
use axum::http::Request as HttpRequest;
use axum::http::{HeaderValue, StatusCode};
use jkbase_control::store::DEFAULT_QUOTA;
use jkbase_objectstore::sigv4;
use tower::ServiceExt; // oneshot

mod bucket_cors;
mod cache_shed;
mod console_api;
mod delete_race;
mod e2e;
mod quota;
mod s3_api;
mod slow_read_meter;
mod slow_tier;
mod slow_tier_remote;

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
            offsite_backup: false,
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
        now_secs(),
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

/// SigV4 header-signed request carrying query params (e.g. the `?cors` subresource).
fn signed_q(
    method: &str,
    path: &str,
    query: &[(&str, &str)],
    akid: &str,
    secret: &str,
    body: &str,
) -> Request {
    let q: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let (auth, amzd) = sigv4::sign_header(
        method,
        "storage.test",
        path,
        &q,
        "UNSIGNED-PAYLOAD",
        akid,
        secret,
        "us-east-1",
        now_secs(),
    );
    let qs = query
        .iter()
        .map(|(k, v)| {
            if v.is_empty() {
                (*k).to_string()
            } else {
                format!("{k}={v}")
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    let uri = if qs.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{qs}")
    };
    HttpRequest::builder()
        .method(method)
        .uri(uri)
        .header("host", "storage.test")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .header("content-length", body.len().to_string())
        .body(Body::from(body.to_string()))
        .unwrap()
}

const CORS_XML: &str = "<CORSConfiguration><CORSRule>\
    <AllowedOrigin>https://app.example.com</AllowedOrigin>\
    <AllowedMethod>GET</AllowedMethod><AllowedMethod>PUT</AllowedMethod>\
    <AllowedHeader>*</AllowedHeader>\
    <ExposeHeader>ETag</ExposeHeader><ExposeHeader>Content-Range</ExposeHeader>\
    <MaxAgeSeconds>3600</MaxAgeSeconds></CORSRule></CORSConfiguration>";

fn hdr(resp: &Response, name: &str) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(String::from)
}

// ---- console (Bearer) object API ---------------------------------------

/// Create a tenant + a session API token; returns the raw bearer token string.
fn mk_tenant_token(store: &Store, tenant_id: &str) -> String {
    use jkbase_control::auth::{self, ApiToken, Tenant};
    store
        .create_tenant(&Tenant {
            id: tenant_id.to_string(),
            email: format!("{tenant_id}@test"),
            password_hash: None,
            created_at: 0,
        })
        .unwrap();
    let raw = format!("tok-{tenant_id}-secret");
    store
        .save_api_token(&ApiToken {
            id: format!("tid-{tenant_id}"),
            tenant_id: tenant_id.to_string(),
            name: "console".to_string(),
            token_hash: auth::hash_token(&raw).unwrap(),
            created_at: 0,
        })
        .unwrap();
    raw
}

fn bearer(method: &str, path: &str, token: &str, ct: &str, body: &str) -> Request {
    HttpRequest::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", ct)
        .header("content-length", body.len().to_string())
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// Every object request takes the map's lock, which a backup lane takes too.
#[test]
fn a_lane_waits_for_the_open_stores_at_normal_priority() {
    let dir = tmp("lane-lock");
    let store = store_at(&dir);
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let theirs = svc.clone();
    let held = svc.projects.lock().unwrap();
    let look = move || assert!(theirs.cached_store("none").is_none());
    assert!(jkbase_pace::priority::watch::waits_at_normal(held, look));
}
