//! What a caller without a key can cost the send API, against the REAL server side: a fake key
//! is refused before its body is read, a flood of them can't block a tenant, and a tenant's
//! in-flight bytes are capped per project.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::StatusCode;
use common::*;
use jkbase_common::mail_edge::*;
use jkbase_mail::api::keygate::LOOKUPS_IN_FLIGHT;
use jkbase_mail::api::{Pool, PoolLimits};
use jkbase_mail::policy::{PolicyClient, PolicyError, UdsPolicyClient};

/// A body that records being polled and never ends.
fn watched_body(polled: Arc<AtomicBool>) -> Body {
    let s = futures_util::stream::poll_fn(move |_| {
        polled.store(true, Ordering::SeqCst);
        std::task::Poll::<Option<Result<bytes::Bytes, std::convert::Infallible>>>::Pending
    });
    Body::new(http_body_util::StreamBody::new(
        futures_util::StreamExt::map(s, |r| r.map(hyper::body::Frame::data)),
    ))
}

/// A made-up key is a prompt 401 and its body is never read. (Before, a fake key's body was read
/// and parsed before the server refused it, so anyone could make the edge hold bytes.)
#[tokio::test]
async fn unknown_key_is_refused_before_its_body_is_read() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let polled = Arc::new(AtomicBool::new(false));
    let t = post_from(
        &edge.app,
        "/v1/send",
        Some("jkmk_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
        "198.51.100.7",
        watched_body(polled.clone()),
    );
    let (s, v) = tokio::time::timeout(Duration::from_secs(2), t)
        .await
        .expect("answered without waiting for the body")
        .unwrap();
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("unauthorized"))
    );
    assert!(!polled.load(Ordering::SeqCst), "the body was read");
    assert_eq!(edge.state.sends.used(), 0);
}

/// The real client, with every key lookup slowed down (a loaded server) and their concurrency
/// recorded.
struct SlowKeys {
    inner: Arc<UdsPolicyClient>,
    now: AtomicUsize,
    peak: AtomicUsize,
}

#[async_trait]
impl PolicyClient for SlowKeys {
    async fn key(&self, k: &str) -> Result<KeyResponse, PolicyError> {
        let n = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(n, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let r = self.inner.key(k).await;
        self.now.fetch_sub(1, Ordering::SeqCst);
        r
    }
    async fn authorize(&self, r: &AuthorizeRequest) -> Result<AuthorizeResponse, PolicyError> {
        self.inner.authorize(r).await
    }
    async fn release(&self, s: &str) -> Result<(), PolicyError> {
        self.inner.release(s).await
    }
    async fn check(&self, s: &str) -> Result<CheckResponse, PolicyError> {
        self.inner.check(s).await
    }
    async fn submitted(&self, s: &str, p: &str) -> Result<(), PolicyError> {
        self.inner.submitted(s, p).await
    }
    async fn failed(&self, s: &str, r: &str) -> Result<(), PolicyError> {
        self.inner.failed(s, r).await
    }
    async fn event(&self, e: &ProviderEvent) -> Result<EventOutcome, PolicyError> {
        self.inner.event(e).await
    }
}

/// Fake keys from hundreds of addresses at once: the server sees a fixed number of lookups at a
/// time, every fake gets a 401 (or a 429 at its own address's limit) without its body being read,
/// and a tenant whose key isn't cached yet still sends, in its own turn rather than behind the
/// whole flood.
#[tokio::test]
async fn unknown_key_flood_from_many_addresses_does_not_block_a_tenant() {
    let h = Harness::new().await;
    let slow = Arc::new(SlowKeys {
        inner: h.policy.clone(),
        now: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    let edge = h.edge_with(slow.clone(), None).await;
    let flood: Vec<_> = (0..300u32)
        .flat_map(|i| {
            let ip = format!("2001:db8:{:x}::1", i + 1);
            (0..3).map(move |_| ip.clone())
        })
        .map(|ip| {
            post_from(
                &edge.app,
                "/v1/send",
                Some("jkmk_fake_fake_fake"),
                &ip,
                stalled_body(4096),
            )
        })
        .collect();
    while slow.now.load(Ordering::SeqCst) < LOOKUPS_IN_FLIGHT {
        tokio::task::yield_now().await;
    }
    // ~600 lookups queued at 20 ms, 8 at a time: the tenant's turn comes after one per waiting
    // address, well inside the lookup wait.
    let tenant = post_from(
        &edge.app,
        "/v1/send",
        Some(&h.secret),
        "172.16.0.9",
        Body::from(send_body("receipts@acme.example", &["bob@example.org"])),
    );
    let (s, v) = tokio::time::timeout(Duration::from_secs(5), tenant)
        .await
        .expect("the tenant's send was blocked")
        .unwrap();
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    for t in flood {
        let (s, v) = t.await.unwrap();
        assert!(
            matches!(
                (s, v["code"].as_str()),
                (StatusCode::UNAUTHORIZED, Some("unauthorized"))
                    | (StatusCode::TOO_MANY_REQUESTS, Some("too_many_requests"))
            ),
            "{s} {v}"
        );
    }
    assert!(slow.peak.load(Ordering::SeqCst) <= LOOKUPS_IN_FLIGHT);
    assert_eq!(edge.state.sends.used(), 0);
}

/// One project holding all it may in slow bodies can't take the pool from another: its next
/// request is its own 429, and the other project still sends.
#[tokio::test]
async fn one_project_cant_exhaust_the_send_pool() {
    let h = Harness::new().await;
    let other = sender(&h.store, "p2", "t2", "other.example", true);
    let small = PoolLimits {
        total_bytes: 64 << 10,
        client_bytes: 32 << 10,
        client_requests: 4,
        process_bytes: 1 << 20,
    };
    let edge = h
        .edge_tuned(h.policy.clone(), None, |st| st.sends = Pool::new(small))
        .await;
    let held: Vec<_> = (1..=2)
        .map(|i| {
            post_from(
                &edge.app,
                "/v1/send",
                Some(&other),
                &format!("192.0.2.{i}"),
                stalled_body(16 << 10),
            )
        })
        .collect();
    while edge.state.sends.used() < 32 << 10 {
        tokio::task::yield_now().await;
    }
    let (s, v) = post_from(
        &edge.app,
        "/v1/send",
        Some(&other),
        "192.0.2.3",
        stalled_body(1),
    )
    .await
    .unwrap();
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("too_many_requests"))
    );
    send_ok(&edge, &h.secret, &["carol@example.org"]).await;
    held.iter().for_each(|t| t.abort());
}
