//! Against a local HTTP server that keeps zones the way Bunny does. Never the real one.

use super::*;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use jkbase_common::cdn::Region;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const KEY: &str = "bnyscpd_very-secret";
const ZONE: u64 = 77;

#[derive(Default)]
struct Fake {
    zone: Value,
    /// Answers to give instead, first come first served.
    instead: VecDeque<(u16, Option<&'static str>, String)>,
    /// `METHOD /path?query`
    seen: Vec<String>,
    bodies: Vec<Value>,
    keys_ok: bool,
    rules_made: usize,
    statistics: Value,
}

type Shared = Arc<Mutex<Fake>>;

async fn answer(
    State(f): State<Shared>,
    method: axum::http::Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut f = f.lock().unwrap();
    f.seen.push(format!("{method} {uri}"));
    f.keys_ok = headers.get("accesskey").is_some_and(|k| k == KEY);
    if let Some((status, retry, text)) = f.instead.pop_front() {
        let mut r = (StatusCode::from_u16(status).unwrap(), text).into_response();
        if let Some(s) = retry {
            r.headers_mut().insert("retry-after", s.parse().unwrap());
        }
        return r;
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    f.bodies.push(body.clone());
    let zone = format!("/pullzone/{ZONE}");
    let path = uri.path().to_string();
    if path == "/statistics" {
        return axum::Json(f.statistics.clone()).into_response();
    }
    if path == "/purge" {
        return StatusCode::NO_CONTENT.into_response();
    }
    let Some(rest) = path.strip_prefix(&zone) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match (method.as_str(), rest) {
        ("GET", "") => return axum::Json(f.zone.clone()).into_response(),
        ("POST", "") => {
            for (k, v) in body.as_object().unwrap() {
                let k = match k.as_str() {
                    "EnableWebpVary" => "EnableWebPVary",
                    k => k,
                };
                // As Bunny does: these two read back as `0.0`, whatever they were set as.
                f.zone[k] = match k {
                    "LimitRatePerSecond" | "LimitRateAfter" => json!(v.as_f64()),
                    _ => v.clone(),
                };
            }
            return axum::Json(f.zone.clone()).into_response();
        }
        ("POST", "/resetSecurityKey") => f.zone["ZoneSecurityKey"] = body["SecurityKey"].clone(),
        ("POST", "/edgerules/addOrUpdate") => {
            let mut rule = body.clone();
            if rule["Guid"].is_null() {
                f.rules_made += 1;
                rule["Guid"] = json!(format!("aa-{}", f.rules_made));
            }
            // As Bunny does: what wasn't given reads back as null.
            for k in ["ActionParameter1", "ActionParameter2", "ActionParameter3"] {
                if rule[k].is_null() {
                    rule[k] = Value::Null;
                }
            }
            let rules = f.zone["EdgeRules"].as_array_mut().unwrap();
            rules.retain(|r| r["Guid"] != rule["Guid"]);
            rules.push(rule);
            return StatusCode::CREATED.into_response();
        }
        ("DELETE", r) if r.starts_with("/edgerules/") => {
            let guid = r.trim_start_matches("/edgerules/").to_string();
            let rules = f.zone["EdgeRules"].as_array_mut().unwrap();
            rules.retain(|r| r["Guid"] != json!(guid));
        }
        ("POST", "/addHostname") => f.zone["Hostnames"].as_array_mut().unwrap().push(json!({
            "Value": body["Hostname"], "ForceSSL": false, "IsSystemHostname": false,
            "HasCertificate": false })),
        ("DELETE", "/removeHostname") => f.zone["Hostnames"]
            .as_array_mut()
            .unwrap()
            .retain(|h| h["Value"] != body["Hostname"]),
        ("POST", "/addCertificate") | ("POST", "/setForceSSL") => {
            for h in f.zone["Hostnames"].as_array_mut().unwrap() {
                if h["Value"] == body["Hostname"] {
                    let k = if rest == "/addCertificate" {
                        "HasCertificate"
                    } else {
                        "ForceSSL"
                    };
                    h[k] = json!(true);
                }
            }
        }
        ("POST", "/purgeCache") => {}
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn fake() -> (Bunny, Shared) {
    let shared: Shared = Arc::new(Mutex::new(Fake {
        zone: json!({
            "Id": ZONE, "Name": "x", "Enabled": true, "Suspended": false,
            "MonthlyBandwidthLimit": 1, "MonthlyBandwidthUsed": 0, "EdgeRules": [],
            "ZoneSecurityKey": "made-by-bunny", "VerifyOriginSSL": false, "StorageZoneId": 0,
            "Hostnames": [{ "Value": "x.b-cdn.net", "IsSystemHostname": true,
                            "HasCertificate": true, "ForceSSL": false }],
        }),
        statistics: json!({}),
        ..Default::default()
    }));
    let app = axum::Router::new()
        .fallback(answer)
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (Bunny::at(base, KEY), shared)
}

fn zone() -> ZoneId {
    ZoneId::new(ZONE).unwrap()
}

fn wanted(blocked: bool) -> Wanted {
    Wanted {
        origin_host: "origin.test".into(),
        origin_secret: Secret::new("77.origin-secret"),
        token_key: crate::TokenKey::new(&"ab".repeat(16)).unwrap(),
        signed_only: false,
        blocked,
    }
}

fn seen(f: &Shared) -> Vec<String> {
    std::mem::take(&mut f.lock().unwrap().seen)
}

#[tokio::test]
async fn a_zone_is_made_as_wanted_and_a_repeat_changes_nothing() {
    let (b, f) = fake().await;
    let fresh = b.read(zone(), None).await.unwrap();
    assert_eq!(fresh.unused(), Ok(()));
    assert_eq!(fresh.cname, "x.b-cdn.net");
    let before = b.read(zone(), Some(&wanted(true))).await.unwrap();
    for name in ["VerifyOriginSSL", "IgnoreQueryStrings", "ZoneSecurityKey"] {
        assert!(before.differences.iter().any(|d| d == name), "{name}");
    }
    seen(&f);

    b.configure(zone(), &wanted(true)).await.unwrap();
    // The block is on before anything else changes.
    assert_eq!(seen(&f)[1], "POST /pullzone/77/edgerules/addOrUpdate");
    let z = b.read(zone(), Some(&wanted(true))).await.unwrap();
    assert_eq!(z.differences, Vec::<String>::new());
    assert!(z.blocked && f.lock().unwrap().keys_ok);

    seen(&f);
    b.configure(zone(), &wanted(true)).await.unwrap();
    assert_eq!(seen(&f), ["GET /pullzone/77"]);

    b.set_blocked(zone(), false).await.unwrap();
    let z = b.read(zone(), Some(&wanted(false))).await.unwrap();
    assert!(
        !z.blocked && z.differences.is_empty(),
        "{:?}",
        z.differences
    );
    assert_eq!(z.rules, 3);
    // Neither secret is among the names of what differs.
    let mut other = wanted(true);
    other.origin_secret = Secret::new("77.another");
    let z = b.read(zone(), Some(&other)).await.unwrap();
    assert_eq!(z.differences.len(), 2);
    assert!(!format!("{z:?}{other:?}").contains("another"));
}

#[tokio::test]
async fn rules_that_are_not_ours_or_come_twice_are_taken_off() {
    let (b, f) = fake().await;
    b.configure(zone(), &wanted(false)).await.unwrap();
    {
        let mut f = f.lock().unwrap();
        let rules = f.zone["EdgeRules"].as_array_mut().unwrap();
        let mut twice = rules[0].clone();
        twice["Guid"] = json!("bb-1");
        rules.push(twice);
        rules.push(json!({ "Guid": "cc-1", "Description": "elsewhere", "Enabled": true }));
    }
    let z = b.read(zone(), Some(&wanted(false))).await.unwrap();
    assert_eq!(z.differences.len(), 2, "{:?}", z.differences);
    b.configure(zone(), &wanted(false)).await.unwrap();
    let z = b.read(zone(), Some(&wanted(false))).await.unwrap();
    assert!(z.differences.is_empty() && z.rules == 3, "{z:?}");
}

#[tokio::test]
async fn hostname_certificate_and_away_again() {
    let (b, _f) = fake().await;
    let cert = Certificate {
        chain_pem: "chain".into(),
        key_pem: Secret::new("private"),
    };
    b.add_hostname(zone(), "p.files.test").await.unwrap();
    b.set_certificate(zone(), "p.files.test", &cert)
        .await
        .unwrap();
    let z = b.read(zone(), None).await.unwrap();
    let h = z.host("P.files.test").unwrap();
    assert!(h.certificate && h.force_https);
    assert!(z.unused().is_err());
    for _ in 0..2 {
        b.remove_hostname(zone(), "p.files.test").await.unwrap();
    }
    assert!(b.read(zone(), None).await.unwrap().hostnames.is_empty());
    for bad in ["", "nodots", "a..b", "a.b/c", "A.b", "a.b:1", "a.b?x"] {
        assert!(b.add_hostname(zone(), bad).await.is_err(), "{bad}");
    }
}

#[test]
fn no_limit_can_never_be_asked_for() {
    assert_eq!(Cap::at_most(0), Cap::LOWEST);
    assert_eq!(Cap::LOWEST.get(), 1);
    assert_eq!(Cap::at_most(u64::MAX).get(), i64::MAX as u64);
    assert!(
        settings::wanted(&wanted(false))
            .get("MonthlyBandwidthLimit")
            .is_none()
    );
    assert!(ZoneId::new(0).is_none() && ZoneId::new(u64::MAX).is_none());
}

#[tokio::test]
async fn the_cap_goes_alone_and_a_zone_without_one_is_never_unused() {
    let (b, f) = fake().await;
    b.set_cap(zone(), Cap::at_most(3_000_000_000_000))
        .await
        .unwrap();
    assert_eq!(
        f.lock().unwrap().bodies.last(),
        Some(&json!({ "MonthlyBandwidthLimit": 3_000_000_000_000u64 }))
    );
    assert_eq!(b.read(zone(), None).await.unwrap().cap, 3_000_000_000_000);
    f.lock().unwrap().zone["MonthlyBandwidthLimit"] = json!(0);
    assert!(b.read(zone(), None).await.unwrap().unused().is_err());
    // Missing isn't 0, nor "used nothing".
    for k in [
        "MonthlyBandwidthLimit",
        "MonthlyBandwidthUsed",
        "Hostnames",
        "EdgeRules",
        "Id",
    ] {
        let (b, f) = fake().await;
        f.lock().unwrap().zone.as_object_mut().unwrap().remove(k);
        assert!(
            matches!(b.read(zone(), None).await, Err(CdnError::BadAnswer { .. })),
            "{k}"
        );
    }
}

#[tokio::test]
async fn retries_are_few_and_only_where_a_repeat_is_harmless() {
    let (b, f) = fake().await;
    let fail = |n: usize, status: u16, retry: Option<&'static str>| {
        let mut f = f.lock().unwrap();
        f.seen.clear();
        f.instead = (0..n).map(|_| (status, retry, String::new())).collect();
    };
    fail(2, 503, None);
    assert!(b.set_cap(zone(), Cap::LOWEST).await.is_ok());
    assert_eq!(seen(&f).len(), 3);
    fail(3, 500, None);
    let e = b.set_cap(zone(), Cap::LOWEST).await.unwrap_err();
    assert!(matches!(e, CdnError::Refused { status: 500, .. }));
    fail(2, 429, Some("0"));
    assert!(b.set_cap(zone(), Cap::LOWEST).await.is_ok());
    // A wait longer than a call may take: the caller's loop comes back.
    fail(1, 429, Some("3600"));
    let e = b.set_cap(zone(), Cap::LOWEST).await.unwrap_err();
    assert!(matches!(e, CdnError::RateLimited { .. }));
    assert_eq!(seen(&f).len(), 1);
    // A new rule is sent once: a lost answer would otherwise make two.
    let raw = b.raw(zone()).await.unwrap();
    fail(1, 502, None);
    assert!(b.put_rule(&raw, &rules::block(true)).await.is_err());
    assert_eq!(seen(&f).len(), 1);
    // But one that wasn't looked at may go again.
    fail(1, 429, Some("0"));
    assert!(b.put_rule(&raw, &rules::block(true)).await.is_ok());
    for (status, is_right) in [
        (
            404,
            (|e| matches!(e, CdnError::NotFound { .. })) as fn(&CdnError) -> bool,
        ),
        (403, |e| matches!(e, CdnError::Forbidden { .. })),
        (302, |e| matches!(e, CdnError::Refused { status: 302, .. })),
    ] {
        fail(1, status, None);
        assert!(is_right(&b.set_cap(zone(), Cap::LOWEST).await.unwrap_err()));
        assert_eq!(seen(&f).len(), 1);
    }
}

#[tokio::test]
async fn errors_never_hold_the_key_nor_what_was_sent() {
    let (b, f) = fake().await;
    let secret = "ab".repeat(16);
    for text in [
        json!({ "ErrorKey": "x.y", "Message": format!("bad key {KEY} {secret}") }).to_string(),
        json!({ "ErrorKey": format!("{KEY} {secret}") }).to_string(),
        format!("{KEY}{secret}"),
    ] {
        f.lock().unwrap().instead = [(400, None, text)].into();
        let e = b.configure(zone(), &wanted(true)).await.unwrap_err();
        let shown = format!("{e} {e:?}");
        assert!(!shown.contains(KEY) && !shown.contains(&secret), "{shown}");
    }
    let gone = Bunny::at("http://127.0.0.1:1".into(), KEY);
    let e = gone.purge_file("p.files.test", "/private-name").await;
    let e = format!("{:?}", e.unwrap_err());
    assert!(
        e.contains("no connection") && !e.contains("private-name"),
        "{e}"
    );
    assert!(Bunny::new(Secret::new("two\nlines")).is_err());
}

#[tokio::test]
async fn one_file_is_purged_by_its_exact_address() {
    let (b, f) = fake().await;
    b.purge_file("p.files.test", "/a%20b/c%2A.wasm")
        .await
        .unwrap();
    assert_eq!(
        seen(&f),
        [
            "POST /purge?url=https%3A%2F%2Fp.files.test%2Fa%2520b%2Fc%252A.wasm&async=false&exactPath=true"
        ]
    );
    for bad in [
        "", "a", "/a*", "/a?b", "/a#b", "/a b", "/a\nb", "/\u{e9}", "/a\\b",
    ] {
        assert!(b.purge_file("p.files.test", bad).await.is_err(), "{bad:?}");
    }
    assert!(b.purge_file("p.files.test/x@evil", "/a").await.is_err());
    assert!(seen(&f).is_empty());
}

#[tokio::test]
async fn usage_is_for_one_zone_and_a_missing_figure_is_an_error() {
    let (b, f) = fake().await;
    let month = Month {
        name: "2026-02".into(),
        start_unix: 1_769_904_000,
        end_unix: 1_772_323_200,
    };
    f.lock().unwrap().statistics = json!({
        "TotalBandwidthUsed": 5_000_000_000_000u64,
        "GeoTrafficDistribution": { "EU: London, UK": 2_000_000_000_000u64, "NA: New York": 1.5,
                                    "SA: Lima, PE": 7, "??": 3, "AF: X": 0 }
    });
    let u = b.usage(zone(), &month).await.unwrap();
    assert_eq!(u.delivered, 5_000_000_000_000);
    assert_eq!(u.by_region.values().sum::<u64>(), u.delivered);
    assert_eq!(u.by_region[&Region::EuropeNorthAmerica], 2_000_000_000_002);
    assert_eq!(u.by_region[&Region::SouthAmerica], 7);
    assert!(u.by_region[&Region::Unknown] > 2_000_000_000_000);
    let asked = seen(&f).remove(0);
    assert!(!asked.contains("hourly"));
    assert!(asked.contains("pullZone=77&dateFrom=2026-02-01T00%3A00%3A00Z&dateTo=2026-02-28T"));

    for bad in [
        json!({}),
        json!({ "TotalBandwidthUsed": null }),
        json!({ "TotalBandwidthUsed": -1 }),
        json!({ "TotalBandwidthUsed": 1, "GeoTrafficDistribution": { "EU": "x" } }),
        json!([]),
    ] {
        f.lock().unwrap().statistics = bad.clone();
        assert!(b.usage(zone(), &month).await.is_err(), "{bad}");
    }
}
