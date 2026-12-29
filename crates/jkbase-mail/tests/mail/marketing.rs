//! The marketing stream end to end (design §4(l)) against the REAL server side: a marketing send
//! carries jkbase's unsubscribe headers, the recipient's pages unsubscribe and undo, the gate
//! drops what was unsubscribed, and the re-subscribe form leads to a confirmation the edge sends
//! on the project's own marketing tenant, whose link lifts only the ticked scopes.

use crate::common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::marketing::*;
use common::*;
use http_body_util::BodyExt;
use jkbase_common::mail_edge::Stream;
use jkbase_common::mail_marketing::ResubRequest;
use jkbase_mail::marketing::MarketingClient;
use jkbase_mail::marketing::confirm::ConfirmWorker;
use jkbase_mail::marketing::pages::{self, PagesState};
use jkbase_mail::marketing::pow::{PowGate, solve};
use serde_json::json;
use tokio::sync::mpsc;
use tower::ServiceExt as _;

struct Pages {
    app: Router,
    resubs: mpsc::Receiver<ResubRequest>,
    client: Arc<dyn MarketingClient>,
}

fn pages(h: &Harness) -> Pages {
    let client: Arc<dyn MarketingClient> = h.policy.clone();
    // 12..=16 bits: every rule of the real gate, puzzles a debug build solves at once.
    let (st, resubs) = PagesState::with(client.clone(), PowGate::with_bits(12, 16), now);
    Pages {
        app: pages::router(st),
        resubs,
        client,
    }
}

async fn page(app: &Router, method: &str, path: &str, form: Option<&str>) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("x-real-ip", "203.0.113.9");
    if form.is_some() {
        req = req.header("content-type", "application/x-www-form-urlencoded");
    }
    let body = form.map_or_else(Body::empty, |f| Body::from(f.to_string()));
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let h = resp.headers();
    if h.get("content-type")
        .is_some_and(|v| v.to_str().unwrap().starts_with("text/html"))
    {
        assert_eq!(h["referrer-policy"], "no-referrer");
        assert_eq!(h["cache-control"], "no-store");
        assert!(
            h["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
    }
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn between<'a>(s: &'a str, a: &str, b: &str) -> &'a str {
    let i = s.find(a).unwrap_or_else(|| panic!("{a} in {s}")) + a.len();
    &s[i..i + s[i..].find(b).unwrap()]
}

#[tokio::test]
async fn marketing_send_carries_jkbase_unsubscribe_headers() {
    let h = Harness::new().await;
    marketing_ready(&h);
    let edge = h.edge().await;
    // A raw marketing send with its own List-Unsubscribe: replaced, not kept.
    let raw = "From: news@acme.example\r\nTo: a@example.org\r\nSubject: hi\r\nList-Unsubscribe: \
<https://evil.example/u>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nHello.\r\n";
    let body = serde_json::to_vec(&json!({
        "raw": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, raw),
        "to": ["a@example.org"], "stream": "marketing", "list": "news",
    }))
    .unwrap();
    let (s, v) = post(&edge.app, "/v1/send", Some(&h.secret), body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    edge.worker.tick(now()).await.unwrap();
    let got = edge.capture.captured();
    let o = h.store.get_mail_outbound(PROJECT).unwrap().unwrap();
    assert_eq!(got[0].provider_tenant, format!("prj-{}-mk", o.mail_id));
    assert_eq!(got[0].configuration_set, format!("prj-{}-mk", o.mail_id));
    let raw = String::from_utf8_lossy(&got[0].raw);
    let t = token_of(&edge, "a@example.org");
    assert!(raw.starts_with(&format!(
        "List-Unsubscribe: <https://mail.jkbase.test/u/{t}>,\r\n <mailto:u-{t}@unsub.m.jkbase.test>\r\n\
List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n"
    )), "{raw}");
    assert!(!raw.contains("evil.example"));
    assert_eq!(raw.matches("List-Unsubscribe-Post").count(), 1);

    // Marketing: exactly one recipient, and a list.
    let (s, _) = post(
        &edge.app,
        "/v1/send",
        Some(&h.secret),
        serde_json::to_vec(&json!({
        "from": "news@acme.example", "to": ["a@example.org", "b@example.org"],
        "subject": "x", "text": "x", "stream": "marketing", "list": "news"}))
        .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, code) = send_marketing(&edge, &h.secret, "a@example.org", "Bad List!").await;
    assert_eq!(
        (s, code.as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "bad_list")
    );
}

#[tokio::test]
async fn unsubscribe_undo_and_the_gate() {
    let h = Harness::new().await;
    marketing_ready(&h);
    let edge = h.edge().await;
    let p = pages(&h);
    assert_eq!(
        send_marketing(&edge, &h.secret, "Bob@Example.org", "news")
            .await
            .0,
        StatusCode::ACCEPTED
    );
    edge.worker.tick(now()).await.unwrap();
    let t = token_of(&edge, "bob@example.org");

    // GET shows the choice and changes nothing.
    let (s, body) = page(&p.app, "GET", &format!("/u/{t}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        body.contains("news") && body.contains("acme.example"),
        "{body}"
    );
    assert_eq!(
        send_marketing(&edge, &h.secret, "bob@example.org", "news")
            .await
            .0,
        StatusCode::ACCEPTED
    );

    // A forged token is just an invalid link.
    let mut forged = t.clone();
    forged.replace_range(38..39, if t.ends_with('a') { "b" } else { "a" });
    assert_eq!(
        page(&p.app, "GET", &format!("/u/{forged}"), None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        page(&p.app, "POST", &format!("/u/{forged}"), Some(""))
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // RFC 8058 one-click: unsubscribes from the list, case-folded; other lists still go.
    let (s, body) = page(
        &p.app,
        "POST",
        &format!("/u/{t}"),
        Some("List-Unsubscribe=One-Click"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let nonce = between(&body, "name=\"nonce\" value=\"", "\"").to_string();
    let (s, code) = send_marketing(&edge, &h.secret, "BOB@example.org", "news").await;
    assert_eq!(
        (s, code.as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "unsubscribed")
    );
    assert_eq!(
        send_marketing(&edge, &h.secret, "bob@example.org", "offers")
            .await
            .0,
        StatusCode::ACCEPTED
    );
    // Transactional mail is not affected.
    send_ok(&edge, &h.secret, &["bob@example.org"]).await;

    // Undo once; the second is refused.
    let (_, body) = page(
        &p.app,
        "POST",
        &format!("/u/{t}/undo"),
        Some(&format!("nonce={nonce}")),
    )
    .await;
    assert!(body.contains("Undone"), "{body}");
    assert_eq!(
        send_marketing(&edge, &h.secret, "bob@example.org", "news")
            .await
            .0,
        StatusCode::ACCEPTED
    );
    let (_, body) = page(
        &p.app,
        "POST",
        &format!("/u/{t}/undo"),
        Some(&format!("nonce={nonce}")),
    )
    .await;
    assert!(
        body.contains("Can&#39;t undo") || body.contains("Can't undo"),
        "{body}"
    );

    // "All" blocks every list; a later unsubscribe (even a no-op) voids an outstanding Undo.
    let (_, body) = page(&p.app, "POST", &format!("/u/{t}"), Some("scope=all")).await;
    let nonce = between(&body, "name=\"nonce\" value=\"", "\"").to_string();
    assert_eq!(
        send_marketing(&edge, &h.secret, "bob@example.org", "offers")
            .await
            .1,
        "unsubscribed"
    );
    let (_, body) = page(&p.app, "POST", &format!("/u/{t}"), Some("scope=all")).await;
    assert!(
        body.contains("already unsubscribed") && !body.contains("nonce"),
        "{body}"
    );
    let (_, body) = page(
        &p.app,
        "POST",
        &format!("/u/{t}/undo"),
        Some(&format!("nonce={nonce}")),
    )
    .await;
    assert!(body.contains("undo"), "{body}");
    assert_eq!(
        send_marketing(&edge, &h.secret, "bob@example.org", "offers")
            .await
            .1,
        "unsubscribed"
    );

    // The mailto path (the inbound MX's call) unsubscribes too, with no Undo.
    assert_eq!(
        send_marketing(&edge, &h.secret, "carol@example.org", "news")
            .await
            .0,
        StatusCode::ACCEPTED
    );
    edge.worker.tick(now()).await.unwrap();
    let t2 = token_of(&edge, "carol@example.org");
    p.client.unsubscribe_mailto(&t2).await.unwrap();
    assert_eq!(
        send_marketing(&edge, &h.secret, "carol@example.org", "news")
            .await
            .1,
        "unsubscribed"
    );
}

/// Solve and post the re-subscribe form for `address`; the response body.
async fn resub_form(p: &Pages, address: &str) -> String {
    let (s, form) = page(&p.app, "GET", &format!("/r/{PROJECT}"), None).await;
    assert_eq!(s, StatusCode::OK);
    let ch = between(&form, "name=\"challenge\" value=\"", "\"").to_string();
    let c = solve(&ch, address).unwrap();
    let body = format!(
        "address={}&challenge={ch}&counter={c}",
        address.replace('@', "%40")
    );
    let (s, done) = page(&p.app, "POST", &format!("/r/{PROJECT}"), Some(&body)).await;
    assert_eq!(s, StatusCode::OK, "{done}");
    done
}

#[tokio::test]
async fn resubscribe_form_confirmation_and_link() {
    let h = Harness::new().await;
    marketing_ready(&h);
    let edge = h.edge().await;
    let mut p = pages(&h);
    for list in ["news", "offers"] {
        assert_eq!(
            send_marketing(&edge, &h.secret, "dan@example.org", list)
                .await
                .0,
            StatusCode::ACCEPTED
        );
    }
    edge.worker.tick(now()).await.unwrap();
    let t = token_of(&edge, "dan@example.org");
    page(&p.app, "POST", &format!("/u/{t}"), Some("scope=all")).await;
    let before = edge.capture.captured().len();

    // The same page for an unsubscribed address and for one this project never mailed.
    let a = resub_form(&p, "dan@example.org").await;
    let b = resub_form(&p, "stranger@example.org").await;
    assert_eq!(a, b);
    // A missing or reused answer is refused (and gets a fresh puzzle).
    let (s, _) = page(
        &p.app,
        "POST",
        &format!("/r/{PROJECT}"),
        Some("address=x%40y.org"),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // The forwarder's work, by hand; then the worker sends what's due.
    while let Ok(r) = p.resubs.try_recv() {
        p.client.resubscribe_request(&r).await.unwrap();
    }
    let o = h.store.get_mail_outbound(PROJECT).unwrap().unwrap();
    let sends_before = h.store.list_mail_sends(PROJECT, 100, true).unwrap().len();
    let events_before = h
        .store
        .list_tenant_mail_events(&o.mail_id, 0, 100)
        .unwrap()
        .len();
    let reserved_before = h
        .store
        .mail_window_counts(&o.mail_id, Stream::Marketing, now())
        .unwrap();
    let worker = ConfirmWorker::new(p.client.clone(), edge.capture.clone());
    assert_eq!(
        worker.tick(now()).await.unwrap(),
        1,
        "only the unsubscribed address"
    );
    let got = edge.capture.captured();
    assert_eq!(got.len(), before + 1);
    let conf = got.last().unwrap();
    assert_eq!(conf.provider_tenant, format!("prj-{}-mk", o.mail_id));
    assert_eq!(conf.from, format!("confirm@{CONFIRM_DOMAIN}"));
    assert_eq!(conf.recipients, vec!["dan@example.org"]);
    let raw = String::from_utf8_lossy(&conf.raw).to_string();
    assert!(!raw.to_ascii_lowercase().contains("reply-to"), "{raw}");
    assert!(raw.contains("acme.example"));
    let link = between(&raw, "https://mail.jkbase.test/c/", "\r\n").to_string();
    // Nothing on the tenant's surfaces: its log, its events, its counts.
    assert_eq!(
        h.store.list_mail_sends(PROJECT, 100, true).unwrap().len(),
        sends_before
    );
    assert_eq!(
        h.store
            .list_tenant_mail_events(&o.mail_id, 0, 100)
            .unwrap()
            .len(),
        events_before
    );
    assert_eq!(
        h.store
            .mail_window_counts(&o.mail_id, Stream::Marketing, now())
            .unwrap(),
        reserved_before
    );
    // A second request inside the 30-day window sends nothing now.
    resub_form(&p, "dan@example.org").await;
    while let Ok(r) = p.resubs.try_recv() {
        p.client.resubscribe_request(&r).await.unwrap();
    }
    assert_eq!(worker.tick(now()).await.unwrap(), 0);

    // GET shows the boxes and changes nothing; POST lifts only what's ticked; then it's spent.
    let (s, view) = page(&p.app, "GET", &format!("/c/{link}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        view.contains("value=\"all\"") && view.contains("value=\"list:news\""),
        "{view}"
    );
    assert_eq!(
        send_marketing(&edge, &h.secret, "dan@example.org", "news")
            .await
            .1,
        "unsubscribed"
    );
    let (s, _) = page(
        &p.app,
        "POST",
        &format!("/c/{link}"),
        Some("lift=list%3Anews"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        send_marketing(&edge, &h.secret, "dan@example.org", "news")
            .await
            .0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        send_marketing(&edge, &h.secret, "dan@example.org", "offers")
            .await
            .1,
        "unsubscribed"
    );
    assert_eq!(
        page(&p.app, "GET", &format!("/c/{link}"), None).await.0,
        StatusCode::NOT_FOUND
    );
}

/// One source's form posts are counted before their bodies are read: a source holding its share
/// with trickled bodies is answered at once, its next body unread, so it can't hold most of the
/// edge's connections; another source's post is served as usual.
#[tokio::test]
async fn form_reads_are_counted_per_source_before_reading() {
    let h = Harness::new().await;
    let p = pages(&h);
    let post = |ip: &str, body: Body| {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/u/{}", "a".repeat(39)))
            .header("x-real-ip", ip)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .unwrap();
        let app = p.app.clone();
        tokio::spawn(async move { app.oneshot(req).await.unwrap().status() })
    };
    let held: Vec<_> = (0..pages::PAGE_SOURCE_REQUESTS)
        .map(|_| post("198.51.100.7", stalled_body(0)))
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let next = post("198.51.100.7", watched_body(polled.clone()));
    let status = tokio::time::timeout(std::time::Duration::from_millis(500), next)
        .await
        .expect("answered without reading")
        .unwrap();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        !polled.load(std::sync::atomic::Ordering::SeqCst),
        "its body was read"
    );
    let other = post("203.0.113.50", Body::from("List-Unsubscribe=One-Click"));
    assert_ne!(other.await.unwrap(), StatusCode::TOO_MANY_REQUESTS);
    held.iter().for_each(|t| t.abort());
}

/// Form reads are counted per page family: sources holding every re-subscribe form read with
/// trickled bodies leave the one-click unsubscribe's reads free, so a recipient can still leave.
#[tokio::test]
async fn trickled_resubscribe_forms_leave_unsubscribe_reads_free() {
    let h = Harness::new().await;
    let p = pages(&h);
    let post = |uri: String, ip: String, body: Body| {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("x-real-ip", ip)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .unwrap();
        let app = p.app.clone();
        tokio::spawn(async move { app.oneshot(req).await.unwrap().status() })
    };
    // 64 sources at their share of 16 fill the family's 1024 reads.
    let held: Vec<_> = (1..=64)
        .flat_map(|n| (0..pages::PAGE_SOURCE_REQUESTS).map(move |_| n))
        .map(|n| {
            post(
                format!("/r/{PROJECT}"),
                format!("198.18.0.{n}"),
                stalled_body(0),
            )
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let blocked = post(
        format!("/r/{PROJECT}"),
        "203.0.113.51".into(),
        Body::from("address=x"),
    );
    assert_eq!(blocked.await.unwrap(), StatusCode::TOO_MANY_REQUESTS);
    let leave = post(
        format!("/u/{}", "a".repeat(39)),
        "203.0.113.50".into(),
        Body::from("List-Unsubscribe=One-Click"),
    );
    assert_ne!(leave.await.unwrap(), StatusCode::TOO_MANY_REQUESTS);
    held.iter().for_each(|t| t.abort());
}
