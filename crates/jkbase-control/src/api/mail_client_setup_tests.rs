//! Mail programs setting themselves up, by the routes as the server serves them: what is said to
//! whom, that nothing is there while mailboxes are off, and what is looked up in DNS.

use super::mail_outbound_tests::json;
use super::mailboxes_tests::{call, ready};
use super::*;
use crate::store::{MailDomainAdd, PlaneStep};
use axum::body::{Body, to_bytes};
use serde_json::{Value, json as j};
use std::sync::Mutex;
use tower::ServiceExt;

const PLATFORM: &str = "jkbase.test";

/// Projects `a` and `b` with a verified mail domain each (`a.example`, `b.example`).
fn platform(tag: &str, on: bool) -> Arc<AppState> {
    let mut st = Arc::into_inner(ready(tag, on)).unwrap();
    st.platform_domain = PLATFORM.into();
    Arc::new(st)
}

/// The same, where `a` has the mailbox jo@a.example, and its servers' name.
async fn with_jo(tag: &str) -> (Arc<AppState>, String) {
    let st = platform(tag, true);
    call(&st, "t1", "POST", "/projects/a/mail/plane", j!({})).await;
    let new = j!({"address": "jo@a.example"});
    let (s, _) = call(&st, "t1", "POST", "/projects/a/mail/mailboxes", new).await;
    assert_eq!(s, StatusCode::OK);
    let plane = st.store.mailbox_plane("a").unwrap().unwrap();
    (st, format!("{}.mail.{PLATFORM}", plane.mbx_id))
}

struct Said {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn ask(st: &Arc<AppState>, method: &str, path: &str, kind: &str, body: String) -> Said {
    let req = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", kind)
        .header("x-real-ip", "192.0.2.1")
        .body(Body::from(body))
        .unwrap();
    let r = router(st.clone(), PLATFORM.into())
        .oneshot(req)
        .await
        .unwrap();
    let (status, headers) = (r.status(), r.headers().clone());
    let body = to_bytes(r.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    Said {
        status,
        headers,
        body,
    }
}

fn question(address: &str) -> String {
    format!(
        "<Autodiscover><Request><EMailAddress>{address}</EMailAddress></Request></Autodiscover>"
    )
}

/// What each kind of program is told about `address`.
async fn all_three(st: &Arc<AppState>, address: &str) -> [Said; 3] {
    let encoded = address.replace('ö', "%C3%B6");
    let config = format!("/mail/config-v1.1.xml?emailaddress={encoded}");
    let form = "application/x-www-form-urlencoded";
    [
        ask(st, "GET", &config, "text/plain", String::new()).await,
        ask(
            st,
            "POST",
            "/mail/autodiscover.xml",
            "text/xml",
            question(address),
        )
        .await,
        ask(
            st,
            "POST",
            "/mail/profile",
            form,
            format!("address={encoded}"),
        )
        .await,
    ]
}

#[tokio::test]
async fn every_address_of_the_domain_is_told_the_same() {
    let (st, host) = with_jo("cs-same").await;
    let jo = all_three(&st, "jo@a.example").await;
    let kinds = [
        "application/xml",
        "application/xml",
        "application/x-apple-aspen-config",
    ];
    for (said, kind) in jo.iter().zip(kinds) {
        assert_eq!(said.status, StatusCode::OK);
        assert_eq!(said.headers["content-type"], kind);
        assert_eq!(said.headers["cache-control"], "no-store");
        assert!(said.body.contains(&host), "{}", said.body);
    }
    // Nobody has this one.
    let nobody = all_three(&st, "al@a.example").await;
    for (n, jo) in nobody.iter().zip(&jo).take(2) {
        assert_eq!(n.status, jo.status);
        assert_eq!(n.headers, jo.headers);
        let body = n.body.replace("al@a.example", "jo@a.example");
        assert_eq!(body, jo.body);
    }
    // The profile's ids are the address's own; all else is the same.
    let but_ids = |said: &Said| -> Vec<String> {
        let lines = said.body.lines().filter(|l| {
            !l.starts_with("<key>PayloadUUID<") && !l.starts_with("<key>PayloadIdentifier<")
        });
        lines
            .map(|l| l.replace("al@a.example", "jo@a.example"))
            .collect()
    };
    assert_eq!(nobody[2].status, jo[2].status);
    assert_eq!(but_ids(&nobody[2]), but_ids(&jo[2]));
    assert_eq!(but_ids(&jo[2]).len() + 8, jo[2].body.lines().count());
}

#[tokio::test]
async fn whoever_has_no_mailboxes_here_gets_one_answer() {
    let (st, _) = with_jo("cs-none").await;
    let none = all_three(&st, "jo@nowhere.example").await;
    // A customer's domain, without mailboxes; and none at all.
    for address in ["jo@b.example", "jo", "jö@a.example"] {
        for (i, said) in all_three(&st, address).await.iter().enumerate() {
            if i == 1 && address == "jo" {
                assert_eq!(said.status, StatusCode::BAD_REQUEST, "{address}");
                continue;
            }
            assert_eq!(said.status, StatusCode::NOT_FOUND, "{address}");
            assert_eq!(
                (&said.headers, &said.body),
                (&none[i].headers, &none[i].body)
            );
        }
    }
    let bare = ask(&st, "GET", "/mail/config-v1.1.xml", "", String::new()).await;
    assert_eq!(bare.status, StatusCode::NOT_FOUND);
}

/// Before its DNS leads here, a domain's being a customer's is nobody's business.
#[tokio::test]
async fn an_unverified_domain_or_a_revoked_project_isnt_named() {
    let (st, _) = with_jo("cs-unverified").await;
    let claimed = crate::store::DomainRecord {
        host: "new.example".into(),
        project_id: "a".into(),
        tenant_id: "t1".into(),
        site: None,
        kind: crate::store::DomainKind::Custom,
        status: crate::store::DomainStatus::Active,
        token: String::new(),
        created_at: 0,
        acme_delegation: None,
    };
    st.store.claim_domain(&claimed).unwrap();
    let added = st.store.add_mail_domain("new.example", "a", "t1", 1);
    assert!(matches!(added.unwrap(), MailDomainAdd::Added(_)));
    for said in all_three(&st, "jo@new.example").await {
        assert_eq!(said.status, StatusCode::NOT_FOUND);
    }
    let listed = |st: &Arc<AppState>| {
        let who = super::mail_outbound_tests::tenant("t1");
        super::mail::list_mail_domains(State(st.clone()), who, Path("a".to_string()))
    };
    let (_, v) = json(listed(&st).await).await;
    assert!(v.to_string().contains("SRV"), "{v}");
    st.store.revoke_mail("a", "", 2).unwrap();
    for said in all_three(&st, "jo@a.example").await {
        assert_eq!(said.status, StatusCode::NOT_FOUND);
    }
    let (_, v) = json(listed(&st).await).await;
    assert!(!v.to_string().contains("SRV"), "{v}");
}

#[tokio::test]
async fn a_mail_server_that_is_down_keeps_its_names() {
    let (st, host) = with_jo("cs-down").await;
    let seen = st.store.mailbox_plane("a").unwrap().unwrap();
    st.store.record_mail_vm(&seen).unwrap();
    let on = st.store.step_mailbox_plane(&seen, PlaneStep::On).unwrap();
    assert!(on.is_some());
    for said in all_three(&st, "jo@a.example").await {
        assert!(said.body.contains(&host), "{}", said.body);
    }
}

#[tokio::test]
async fn while_mailboxes_are_off_nothing_is_there() {
    let st = platform("cs-off", false);
    let big = "x".repeat(64 * 1024);
    for path in [
        "/mail/config-v1.1.xml?emailaddress=jo@a.example",
        "/mail/autodiscover.xml",
        "/mail/profile",
        "/mail/profile.js",
    ] {
        for method in ["GET", "POST", "PUT"] {
            let kind = "application/x-www-form-urlencoded";
            let said = ask(&st, method, path, kind, big.clone()).await;
            let other = ask(&st, method, "/mail/no-such-thing", kind, big.clone()).await;
            assert_eq!(said.status, StatusCode::NOT_FOUND, "{method} {path}");
            assert_eq!((said.headers, said.body), (other.headers, other.body));
        }
    }
    let list = Path("a".to_string());
    let who = super::mail_outbound_tests::tenant("t1");
    let (_, v) = json(super::mail::list_mail_domains(State(st), who, list).await).await;
    assert!(!v.to_string().contains("SRV"), "{v}");
}

#[tokio::test]
async fn a_question_is_short_and_not_asked_too_often() {
    let (st, _) = with_jo("cs-often").await;
    let long = question(&"x".repeat(9000));
    let said = ask(&st, "POST", "/mail/autodiscover.xml", "text/xml", long).await;
    assert_eq!(said.status, StatusCode::PAYLOAD_TOO_LARGE);

    let headers =
        |ip: &str| HeaderMap::from_iter([("x-real-ip".parse().unwrap(), ip.parse().unwrap())]);
    let now = std::time::Instant::now();
    while st.setup_limits.asks(&headers("192.0.2.1"), now) {}
    for said in all_three(&st, "jo@a.example").await {
        assert_eq!(said.status, StatusCode::TOO_MANY_REQUESTS);
    }
    assert!(st.setup_limits.asks(&headers("192.0.2.2"), now));
}

#[tokio::test]
async fn the_setup_page_may_send_its_form_home_alone() {
    let (st, _) = with_jo("cs-page").await;
    let page = ask(&st, "GET", "/mail/setup", "", String::new()).await;
    let policy = page.headers["content-security-policy"].to_str().unwrap();
    assert!(policy.starts_with("default-src 'none'") && policy.contains("form-action 'self'"));
    assert!(page.body.contains(r#"action="/mail/profile""#));
    assert!(
        page.body.contains(r#"target="_blank""#),
        "the password stays"
    );
    assert!(page.body.contains(r#"src="/mail/profile.js""#));
    let script = ask(&st, "GET", "/mail/profile.js", "", String::new()).await;
    assert_eq!(script.status, StatusCode::OK);
    assert!(!script.body.contains("password\""), "{}", script.body);
}

type Asked = Arc<Mutex<Vec<(String, &'static str)>>>;

/// DNS where a name answers what `zone` says, and `down` doesn't answer.
fn dns(
    st: Arc<AppState>,
    zone: Vec<(&'static str, String)>,
    down: &'static str,
) -> (Arc<AppState>, Asked) {
    let mut st = Arc::into_inner(st).unwrap();
    let asked = Asked::default();
    let seen = asked.clone();
    st.dns_lookup = Arc::new(move |name, rtype| {
        seen.lock().unwrap().push((name.clone(), rtype));
        let answers = zone.iter().filter(|(n, _)| rtype == "SRV" && *n == name);
        let answers = answers.map(|(_, a)| a.clone()).collect();
        let fails = name == down;
        Box::pin(async move {
            anyhow::ensure!(!fails, "SERVFAIL");
            Ok(answers)
        })
    });
    (Arc::new(st), asked)
}

async fn verify(st: &Arc<AppState>, who: &str) -> (StatusCode, Value) {
    let path = Path(("a".to_string(), "a.example".to_string()));
    let who = super::mail_outbound_tests::tenant(who);
    json(super::mail::verify_mail_domain(State(st.clone()), who, path).await).await
}

#[tokio::test]
async fn the_srv_records_are_listed_and_checked() {
    let (st, host) = with_jo("cs-srv").await;
    let zone = vec![
        // Another priority and weight, a root dot, capitals.
        (
            "_imaps._tcp.a.example",
            format!("5 0 993 {}.", host.to_uppercase()),
        ),
        ("_submissions._tcp.a.example", format!("0 1 587 {host}.")),
        (
            "_caldavs._tcp.a.example",
            "0 1 443 elsewhere.example.".into(),
        ),
        (
            "_autodiscover._tcp.a.example",
            format!("0 1 443 autodiscover.{PLATFORM}."),
        ),
    ];
    let (st, asked) = dns(st, zone, "_carddavs._tcp.a.example");
    let (s, v) = verify(&st, "t1").await;
    assert_eq!((s, &v["status"]), (StatusCode::OK, &j!("verified")));
    let checks = v["checks"].as_array().unwrap();
    let srv: Vec<_> = checks.iter().filter(|c| c["type"] == "SRV").collect();
    let said: Vec<_> = srv
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["result"].as_str().unwrap()))
        .collect();
    assert_eq!(
        said,
        [
            ("_imaps._tcp.a.example", "ok"),
            ("_submissions._tcp.a.example", "missing"),
            ("_caldavs._tcp.a.example", "missing"),
            ("_carddavs._tcp.a.example", "lookup_failed"),
            ("_autodiscover._tcp.a.example", "ok"),
        ]
    );
    assert_eq!(srv[0]["expected"], format!("0 1 993 {host}"));
    // Nothing an answer names is asked for.
    let asked = std::mem::take(&mut *asked.lock().unwrap());
    assert!(
        asked.iter().all(|(name, _)| name.ends_with(".a.example")),
        "{asked:?}"
    );
    assert_eq!(asked.iter().filter(|(_, t)| *t == "SRV").count(), 5);

    let list = Path("a".to_string());
    let who = super::mail_outbound_tests::tenant("t1");
    let (_, v) = json(super::mail::list_mail_domains(State(st), who, list).await).await;
    let records = v[0]["records"].as_array().unwrap();
    let srv: Vec<_> = records.iter().filter(|r| r["type"] == "SRV").collect();
    assert_eq!(srv.len(), 5);
    assert!(srv.iter().all(|r| r["required"] == false), "{srv:?}");
}

#[tokio::test]
async fn dns_is_asked_for_the_owner_alone_and_not_endlessly() {
    let (st, _) = with_jo("cs-srv-limit").await;
    let (st, asked) = dns(st, vec![], "");
    let (s, _) = verify(&st, "t2").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(asked.lock().unwrap().is_empty());
    let mut refused = false;
    for _ in 0..100 {
        refused |= verify(&st, "t1").await.0 == StatusCode::TOO_MANY_REQUESTS;
    }
    assert!(refused);
}

/// Without mailboxes a domain's records and checks are what they were.
#[tokio::test]
async fn a_project_without_mailboxes_sees_no_srv_records() {
    let (st, asked) = dns(platform("cs-srv-none", true), vec![], "");
    let (s, v) = verify(&st, "t1").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["checks"].as_array().unwrap().len(), 3);
    assert!(asked.lock().unwrap().iter().all(|(_, t)| *t == "CNAME"));
}
