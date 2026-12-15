//! `CloudflareDns` against an in-process fake of the Cloudflare v4 API: the guard holds at the
//! provider itself, whatever ids or names the caller hands it.

use super::*;
use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use jkbase_control::mail::dns::RecordType;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Fake {
    records: Vec<serde_json::Value>,
    next: u32,
    /// Mutating calls that reached the fake: (method, id-or-name).
    writes: Vec<(String, String)>,
}

type Shared = Arc<Mutex<Fake>>;

fn ok(result: serde_json::Value) -> Json<serde_json::Value> {
    Json(serde_json::json!({"success": true, "errors": [], "result": result,
        "result_info": {"total_pages": 1}}))
}

async fn zone() -> Json<serde_json::Value> {
    ok(serde_json::json!({"name": "jkbase.app"}))
}

async fn list(State(s): State<Shared>) -> Json<serde_json::Value> {
    // Ignores `name.endswith` on purpose: the client must filter by itself.
    ok(serde_json::Value::Array(s.lock().unwrap().records.clone()))
}

async fn create(State(s): State<Shared>, Json(mut b): Json<serde_json::Value>) -> Json<serde_json::Value> {
    let mut f = s.lock().unwrap();
    f.next += 1;
    b["id"] = format!("r{}", f.next).into();
    f.writes.push(("POST".into(), b["name"].as_str().unwrap().into()));
    f.records.push(b.clone());
    ok(b)
}

async fn one(State(s): State<Shared>, Path((_z, id)): Path<(String, String)>) -> Json<serde_json::Value> {
    let f = s.lock().unwrap();
    match f.records.iter().find(|r| r["id"] == id.as_str()) {
        Some(r) => ok(r.clone()),
        None => Json(serde_json::json!({"success": false, "errors": [{"code": 81044, "message": "not found"}]})),
    }
}

async fn put(
    State(s): State<Shared>,
    Path((_z, id)): Path<(String, String)>,
    Json(mut b): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let mut f = s.lock().unwrap();
    f.writes.push(("PUT".into(), id.clone()));
    b["id"] = id.clone().into();
    if let Some(r) = f.records.iter_mut().find(|r| r["id"] == id.as_str()) {
        *r = b.clone();
    }
    ok(b)
}

async fn del(State(s): State<Shared>, Path((_z, id)): Path<(String, String)>) -> Json<serde_json::Value> {
    let mut f = s.lock().unwrap();
    f.writes.push(("DELETE".into(), id.clone()));
    f.records.retain(|r| r["id"] != id.as_str());
    ok(serde_json::json!({"id": id}))
}

async fn fake(records: Vec<serde_json::Value>) -> (CloudflareDns, Shared) {
    let shared: Shared = Arc::new(Mutex::new(Fake {
        records,
        ..Default::default()
    }));
    let app = Router::new()
        .route("/zones/{z}", get(zone))
        .route("/zones/{z}/dns_records", get(list).post(create))
        .route("/zones/{z}/dns_records/{id}", get(one).put(put).delete(del))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let guard = MailDnsGuard::new("m.jkbase.app").unwrap();
    let dns = CloudflareDns::with_api(format!("http://{addr}"), "test-token".into(), "zone123".into(), guard).unwrap();
    (dns, shared)
}

const DOM: &str = "dom-0123456789abcdef0123456789abcdef";

fn rec(id: &str, name: &str, rtype: &str, content: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "name": name, "type": rtype, "content": content, "ttl": 300})
}

fn txt(name: &str) -> DnsRecord {
    DnsRecord {
        name: name.into(),
        rtype: RecordType::Txt,
        content: "\"v=spf1 -all\"".into(),
        priority: None,
        ttl: 300,
    }
}

#[tokio::test]
async fn listing_returns_only_guarded_names() {
    let (dns, _) = fake(vec![
        rec("a", "api.jkbase.app", "A", "1.2.3.4"),
        rec("b", "unsub.m.jkbase.app", "MX", "x"),
        rec("c", &format!("{DOM}.bounce.m.jkbase.app"), "TXT", "\"v=spf1\""),
        rec("d", &format!("jk1.{DOM}.dkim.evilm.jkbase.app"), "TXT", "x"),
    ])
    .await;
    let got = dns.list_records().await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].id, "c");
}

#[tokio::test]
async fn writes_outside_the_fence_never_reach_cloudflare() {
    let (dns, shared) = fake(vec![
        rec("plat", "api.jkbase.app", "A", "1.2.3.4"),
        rec("ours", &format!("{DOM}.bounce.m.jkbase.app"), "TXT", "\"v=spf1\""),
    ])
    .await;
    // Create at a platform name, a look-alike, and a name merely under m.
    for name in ["api.jkbase.app", "x.evilm.jkbase.app", "unsub.m.jkbase.app"] {
        assert!(dns.create_record(&txt(name)).await.is_err(), "{name}");
    }
    // Update/delete a platform record by id, even with an in-fence new name.
    let ours = format!("{DOM}.bounce.m.jkbase.app");
    assert!(dns.update_record("plat", &txt(&ours)).await.is_err());
    assert!(dns.delete_record("plat").await.is_err());
    // Move our record out of the fence.
    assert!(dns.update_record("ours", &txt("api.jkbase.app")).await.is_err());
    // Ids that aren't Cloudflare-shaped are never spliced into a URL.
    assert!(dns.delete_record("../../zones").await.is_err());
    assert!(shared.lock().unwrap().writes.is_empty(), "{:?}", shared.lock().unwrap().writes);

    // In-fence writes go through.
    dns.update_record("ours", &txt(&ours)).await.unwrap();
    dns.create_record(&txt(&format!("jk2.{DOM}.dkim.m.jkbase.app"))).await.unwrap();
    dns.delete_record("ours").await.unwrap();
    let writes = shared.lock().unwrap().writes.clone();
    assert_eq!(writes.len(), 3, "{writes:?}");
    assert!(shared.lock().unwrap().records.iter().any(|r| r["id"] == "plat"));
}

#[tokio::test]
async fn zone_check_requires_the_suffix_inside_the_zone() {
    let (dns, _) = fake(vec![]).await;
    assert_eq!(dns.verify_zone().await.unwrap(), "jkbase.app");
    let (other, _) = fake(vec![]).await;
    let guard = MailDnsGuard::new("m.jkhost.app").unwrap();
    let api = other.api.clone();
    let mismatched = CloudflareDns::with_api(api, "t".into(), "zone123".into(), guard).unwrap();
    assert!(mismatched.verify_zone().await.is_err());
}

/// Live round trip against real Cloudflare, run by hand only:
/// `JKBASE_MAIL_DNS_LIVE_ZONE=<zone id> JKBASE_MAIL_DNS_LIVE_ZONE_NAME=<zone name>
/// JKBASE_MAIL_DNS_LIVE_TOKEN_FILE=<path> cargo test -p jkbase-server live_cloudflare -- --ignored`
/// (`verify_zone` confirms the id and name agree). Writes two TTL-60 records under
/// `jkm-live.<zone>` and deletes them again. Refuses the platform's own `jkbase.app` zone.
#[tokio::test]
#[ignore]
async fn live_cloudflare_round_trip() {
    let zone = std::env::var("JKBASE_MAIL_DNS_LIVE_ZONE").expect("JKBASE_MAIL_DNS_LIVE_ZONE");
    let token_file = std::env::var("JKBASE_MAIL_DNS_LIVE_TOKEN_FILE").expect("JKBASE_MAIL_DNS_LIVE_TOKEN_FILE");
    let token = std::fs::read_to_string(token_file).unwrap().trim().to_string();
    let zone_name = std::env::var("JKBASE_MAIL_DNS_LIVE_ZONE_NAME").expect("JKBASE_MAIL_DNS_LIVE_ZONE_NAME");
    let zone_name = zone_name.trim().trim_end_matches('.').to_ascii_lowercase();
    assert_ne!(zone_name, "jkbase.app", "never write to the live platform zone");
    let guard = MailDnsGuard::new(&format!("jkm-live.{zone_name}")).unwrap();
    let dns = CloudflareDns::new(token, zone, guard.clone()).unwrap();
    assert_eq!(dns.verify_zone().await.unwrap(), zone_name);

    let bounce = guard.bounce_name(DOM);
    let dkim = guard.dkim_name(jkbase_control::mail::dkim::Selector::Jk1, DOM);
    let long = jkbase_control::mail::dkim::dkim_txt_value(&"A".repeat(392));
    let rec = |name: &str, value: &str| DnsRecord {
        name: name.into(),
        rtype: RecordType::Txt,
        content: jkbase_control::mail::dkim::txt_wire_content(value),
        priority: None,
        ttl: 60,
    };
    let result = async {
        anyhow::ensure!(dns.list_records().await?.is_empty(), "suffix not empty before the test");
        dns.create_record(&rec(&bounce, "v=spf1 -all")).await?;
        dns.create_record(&rec(&dkim, &long)).await?;
        let listed = dns.list_records().await?;
        anyhow::ensure!(listed.len() == 2, "listed {listed:?}");
        let d = listed.iter().find(|r| r.name == dkim).expect("dkim listed");
        anyhow::ensure!(jkbase_control::mail::dkim::normalize_txt(&d.content) == long, "chunked TXT changed: {}", d.content);
        let b = listed.iter().find(|r| r.name == bounce).expect("bounce listed");
        dns.update_record(&b.id, &rec(&bounce, "v=spf1 include:amazonses.com -all")).await?;
        let after = dns.list_records().await?;
        anyhow::ensure!(after.iter().any(|r| r.content.contains("amazonses")), "update not applied");
        Ok(())
    }
    .await;
    for r in dns.list_records().await.unwrap() {
        dns.delete_record(&r.id).await.unwrap();
    }
    assert!(dns.list_records().await.unwrap().is_empty(), "cleanup left records");
    result.unwrap();
}
