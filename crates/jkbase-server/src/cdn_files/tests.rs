//! Changes to DNS, against an in-process stand-in for Cloudflare's API.

use super::*;
use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

type Zone = Arc<Mutex<Vec<Value>>>;

fn ok(result: Value) -> Json<Value> {
    Json(json!({"success": true, "errors": [], "result": result}))
}

/// Ignores the filter: the client mustn't rely on it.
async fn list(State(z): State<Zone>) -> Json<Value> {
    ok(Value::Array(lock(&z).clone()))
}

async fn create(State(z): State<Zone>, Json(mut r): Json<Value>) -> Json<Value> {
    let mut z = lock(&z);
    r["id"] = format!("new{}", z.len()).into();
    z.push(r.clone());
    ok(r)
}

async fn one(State(z): State<Zone>, Path(id): Path<String>) -> Json<Value> {
    ok(lock(&z).iter().find(|r| r["id"] == *id).unwrap().clone())
}

async fn change(
    State(z): State<Zone>,
    Path(id): Path<String>,
    Json(mut r): Json<Value>,
) -> Json<Value> {
    r["id"] = id.clone().into();
    *lock(&z).iter_mut().find(|r| r["id"] == *id).unwrap() = r.clone();
    ok(r)
}

async fn remove(State(z): State<Zone>, Path(id): Path<String>) -> Json<Value> {
    lock(&z).retain(|r| r["id"] != *id);
    ok(json!({"id": id}))
}

struct NoCerts;

#[async_trait]
impl Certificates for NoCerts {
    fn have(&self, _: &str) -> Option<(String, String)> {
        None
    }
    fn due(&self, _: &str) -> bool {
        false
    }
    async fn order(&self, _: &str) -> Option<Result<()>> {
        None
    }
}

fn a(id: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "type": "A", "content": "192.0.2.1"})
}

#[tokio::test]
async fn only_the_projects_own_record_is_ever_changed() {
    let others = vec![
        a("wild", "*.files.example.test"),
        a("files", "files.example.test"),
        a("api", "api.example.test"),
        a("hand", "taken.files.example.test"),
    ];
    let zone: Zone = Arc::new(Mutex::new(others.clone()));
    let app = Router::new()
        .route(
            "/zones/z1",
            get(|| async { ok(json!({"name": "example.test"})) }),
        )
        .route("/zones/z1/dns_records", get(list).post(create))
        .route(
            "/zones/z1/dns_records/{id}",
            get(one).put(change).delete(remove),
        )
        .with_state(zone.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let names = Names::new("example.test");
    let dns = Arc::new(Cloudflare::with_api(&api, "test", "z1", names.clone()).unwrap());
    // Public DNS, which here may lag behind the zone.
    let public: Arc<Mutex<Option<String>>> = Arc::default();
    let says = public.clone();
    let lookup: DnsLookup = Arc::new(move |name, _| {
        let answer = lock(&says)
            .clone()
            .filter(|_| name == "app.files.example.test");
        Box::pin(async move { Ok(answer.into_iter().collect()) })
    });
    let files = CdnFiles::new(names, dns.clone(), Arc::new(NoCerts), lookup);

    let host = files.hostname("app").await.unwrap();
    assert_eq!(host, "app.files.example.test");
    files.point_at_zone(&host, "z7.cdn.test").await.unwrap();
    let new = lock(&zone).last().unwrap().clone();
    assert_eq!(
        (&new["name"], &new["content"]),
        (&json!(host), &json!("z7.cdn.test"))
    );
    *lock(&public) = Some("z7.cdn.test.".into());

    // Neither what is no files address, nor a record somebody else made.
    for bad in [
        "*.files.example.test",
        "files.example.test",
        "api.example.test",
        "x.app.files.example.test",
        "_direct.files.example.test",
        "app.files.example.test.evil.test",
        ".files.example.test",
        "taken.files.example.test",
    ] {
        assert!(
            files.point_at_zone(bad, "z7.cdn.test").await.is_err(),
            "{bad}"
        );
        assert!(files.point_away(bad).await.is_err(), "{bad}");
    }
    for id in ["wild", "api", "hand"] {
        assert!(dns.change(id, &host, "z7.cdn.test").await.is_err(), "{id}");
        assert!(dns.remove(id, &host).await.is_err(), "{id}");
    }
    assert!(files.hostname("*").await.is_err());

    // Away only once public DNS says so.
    assert!(!files.point_away(&host).await.unwrap());
    assert_eq!(
        *lock(&zone),
        others,
        "its record is gone, the rest untouched"
    );
    *lock(&public) = None;
    assert!(files.point_away(&host).await.unwrap());

    // With a challenge below it, the wildcard doesn't answer for the name: it is led there.
    files.point_at_zone(&host, "z7.cdn.test").await.unwrap();
    let below = format!("_acme-challenge.{host}");
    lock(&zone).push(json!({"id": "txt", "name": below, "type": "TXT", "content": "x"}));
    assert!(files.point_away(&host).await.unwrap());
    let to = |r: &Value| r["name"] == *host && r["content"] == "_direct.files.example.test";
    assert!(lock(&zone).iter().any(to));
}
