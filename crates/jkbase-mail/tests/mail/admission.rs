//! What a caller can cost the send API, against the REAL server side: a fake key, or one whose
//! project can't send, is refused before its body is read; a flood of them can't block a tenant;
//! and a tenant's requests and bytes in flight are capped per tenant, however many projects it has.

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::StatusCode;
use common::*;
use jkbase_common::mail_edge::*;
use jkbase_mail::api::keygate::LOOKUPS_IN_FLIGHT;
use jkbase_mail::api::{ClientId, GATE_LIMITS, GateLimits, KeyGate, Pool, PoolLimits, SEND_POOL};
use jkbase_mail::policy::{PolicyClient, PolicyError, UdsPolicyClient};

/// `key`'s send from `ip` is a prompt 401 whose body is never read.
async fn refused_unread(edge: &Edge, key: &str, ip: &str) {
    let polled = Arc::new(AtomicBool::new(false));
    let t = post_from(
        &edge.app,
        "/v1/send",
        Some(key),
        ip,
        watched_body(polled.clone()),
    );
    let (s, v) = tokio::time::timeout(Duration::from_secs(2), t)
        .await
        .expect("answered without waiting for the body")
        .unwrap();
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("unauthorized")),
        "{v}"
    );
    assert!(!polled.load(Ordering::SeqCst), "the body was read");
    assert_eq!(
        (edge.state.sends.used(), edge.state.sends.requests()),
        (0, 0)
    );
}

/// A made-up key is a prompt 401 and its body is never read. (Before, a fake key's body was read
/// and parsed before the server refused it, so anyone could make the edge hold bytes.)
#[tokio::test]
async fn unknown_key_is_refused_before_its_body_is_read() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let fake = "jkmk_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    refused_unread(&edge, fake, "198.51.100.7").await;
}

/// A real key of a project no admin approved is no better than a made-up one: any tenant can
/// mint 25 per project, so if it bought a body read, keys would be free edge memory.
#[tokio::test]
async fn an_unapproved_projects_key_is_refused_before_its_body_is_read() {
    let h = Harness::new().await;
    let unapproved = sender(&h.store, "p2", "t2", "other.example", false);
    let edge = h.edge().await;
    refused_unread(&edge, &unapproved, "198.51.100.7").await;
}

/// A paused project's key, and one paused after its key was cached: the send that finds the
/// pause (at `authorize`) forgets the key, so the next is refused before its body.
#[tokio::test]
async fn a_paused_projects_key_is_refused_before_its_body_is_read() {
    let h = Harness::new().await;
    let paused = sender(&h.store, "p2", "t2", "paused.example", true);
    h.store
        .pause_mail_outbound("p2", None, "abuse", now())
        .unwrap();
    let edge = h.edge().await;
    refused_unread(&edge, &paused, "198.51.100.7").await;

    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    h.store
        .pause_mail_outbound(PROJECT, None, "abuse", now())
        .unwrap();
    let (s, v) = post(
        &edge.app,
        "/v1/send",
        Some(&h.secret),
        send_body("receipts@acme.example", &["a@example.org"]),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("paused"))
    );
    refused_unread(&edge, &h.secret, "198.51.100.8").await;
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
    async fn submitted_letter(
        &self,
        id: &str,
        to: &[String],
        pid: &str,
        message_id: Option<&str>,
    ) -> Result<(), PolicyError> {
        self.inner.submitted_letter(id, to, pid, message_id).await
    }
    async fn submitted(&self, s: &str, to: &str, p: &str) -> Result<(), PolicyError> {
        self.inner.submitted(s, to, p).await
    }
    async fn failed(&self, s: &str, to: Option<&str>, r: &str) -> Result<(), PolicyError> {
        self.inner.failed(s, to, r).await
    }
    async fn event(&self, e: &ProviderEvent) -> Result<EventOutcome, PolicyError> {
        self.inner.event(e).await
    }
    async fn health(&self) -> Result<(), PolicyError> {
        self.inner.health().await
    }
}

/// Fake keys from many addresses at once: the server sees a fixed number of lookups at a
/// time, every fake gets a 401 (or a 429 at its own address's limit, or a 503 once it has waited
/// its turn out) without its body being read, and a tenant whose key isn't cached yet still
/// sends, in its own turn rather than behind the whole flood.
///
/// Sized so that order matters: 50 addresses × 8 queued lookups at 20 ms, 8 at a time, is 1 s of
/// backlog, twice the 0.5 s a lookup may wait. Round-robin serves the tenant after one lookup per
/// waiting address (50 × 20 ms / 8 = 0.13 s); first-come-first-served would time it out.
#[tokio::test]
async fn unknown_key_flood_from_many_addresses_does_not_block_a_tenant() {
    const SOURCES: u32 = 50;
    const PER_SOURCE: usize = 8;
    let h = Harness::new().await;
    let slow = Arc::new(SlowKeys {
        inner: h.policy.clone(),
        now: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    let wait = Duration::from_millis(500);
    let gate = GateLimits {
        source_pending: PER_SOURCE,
        wait,
        ..GATE_LIMITS
    };
    let edge = h
        .edge_tuned(slow.clone(), None, |st| st.keys = KeyGate::new(gate))
        .await;
    let flood: Vec<_> = (0..SOURCES)
        .flat_map(|i| {
            let ip = format!("2001:db8:{:x}::1", i + 1);
            (0..PER_SOURCE + 1).map(move |_| ip.clone())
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
    let tenant = post_from(
        &edge.app,
        "/v1/send",
        Some(&h.secret),
        "172.16.0.9",
        Body::from(send_body("receipts@acme.example", &["bob@example.org"])),
    );
    let (s, v) = tokio::time::timeout(wait + Duration::from_secs(1), tenant)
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
                    | (StatusCode::SERVICE_UNAVAILABLE, Some("busy"))
            ),
            "{s} {v}"
        );
    }
    assert!(slow.peak.load(Ordering::SeqCst) <= LOOKUPS_IN_FLIGHT);
    assert_eq!(edge.state.sends.used(), 0);
}

/// One tenant's many projects share one tenant's share: neither their bytes nor their requests
/// (each a connection held) can take the pool from another tenant. Charged per project, as
/// before, a tenant with N cheap projects had N shares: three here would fill the pool's bytes,
/// and every other tenant would get a 503.
#[tokio::test]
async fn many_projects_of_one_tenant_cant_exhaust_the_pool_for_another() {
    let h = Harness::new().await;
    let keys: Vec<String> = (0..3)
        .map(|i| {
            sender(
                &h.store,
                &format!("q{i}"),
                "t2",
                &format!("q{i}.example"),
                true,
            )
        })
        .collect();
    let small = PoolLimits {
        total_bytes: 96 << 10,
        total_requests: 12,
        client_bytes: 32 << 10,
        client_requests: 4,
        process_bytes: 1 << 20,
        client_process_bytes: 1 << 20,
    };
    let edge = h
        .edge_tuned(h.policy.clone(), None, |st| st.sends = Pool::new(small))
        .await;
    let mut ip = 0;
    let mut start = |key: &str, body: Body| {
        ip += 1;
        post_from(
            &edge.app,
            "/v1/send",
            Some(key),
            &format!("192.0.2.{ip}"),
            body,
        )
    };
    // Bytes: every project starts two bodies of 16 KiB and stalls. The tenant holds its 32 KiB,
    // in two of them; the rest are its own 429s.
    let bytes: Vec<_> = keys
        .iter()
        .flat_map(|k| [k, k])
        .map(|k| start(k, stalled_body(16 << 10)))
        .collect();
    while bytes.iter().filter(|t| t.is_finished()).count() < 4 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        (edge.state.sends.used(), edge.state.sends.requests()),
        (32 << 10, 2)
    );
    send_ok(&edge, &h.secret, &["carol@example.org"]).await;

    // Requests: every project opens four more that send nothing. The tenant holds four requests
    // in all (two more), so it can't fill the pool's request count (nor the connections it
    // bounds); the other ten are its own 429s.
    let empty: Vec<_> = keys
        .iter()
        .flat_map(|k| [k, k, k, k])
        .map(|k| start(k, stalled_body(0)))
        .collect();
    while empty.iter().filter(|t| t.is_finished()).count() < 10 {
        tokio::task::yield_now().await;
    }
    let (done, held): (Vec<_>, Vec<_>) = empty.into_iter().partition(|t| t.is_finished());
    for t in done {
        let (s, v) = t.await.unwrap();
        assert_eq!(
            (s, v["code"].as_str()),
            (StatusCode::TOO_MANY_REQUESTS, Some("too_many_requests"))
        );
    }
    assert_eq!(edge.state.sends.requests(), 4);
    send_ok(&edge, &h.secret, &["dave@example.org"]).await;
    bytes.iter().chain(&held).for_each(|t| t.abort());
}

/// Parse work is the tenant's too: another tenant with its share of the parse budget taken and
/// more large bodies queued behind it (as many maximal, deeply nested messages would) doesn't
/// delay this tenant's send. Without a per-tenant share its three bodies would hold the whole
/// budget, and the send would wait for it ([`jkbase_mail::api::admission::PROCESS_WAIT`]).
#[tokio::test]
async fn one_tenants_parse_work_does_not_delay_another_tenants_send() {
    let h = Harness::new().await;
    let tuned = PoolLimits {
        process_bytes: 3 << 20,
        client_process_bytes: 1 << 20,
        ..SEND_POOL
    };
    let edge = h
        .edge_tuned(h.policy.clone(), None, |st| st.sends = Pool::new(tuned))
        .await;
    let heavy = ClientId::Tenant("t2".into());
    let tickets: Vec<_> = (0..3)
        .map(|_| edge.state.sends.enter(heavy.clone()).unwrap())
        .collect();
    // One body's parse holds the tenant's share; two more wait for it.
    let first = tickets[0].process(1 << 20).await.unwrap();
    // What they get is held until the send is done.
    let waiting = async {
        let work = tickets[1..].iter().map(|t| t.process(1 << 20));
        let _held = futures_util::future::join_all(work).await;
        std::future::pending::<()>().await
    };
    let send = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            send_ok(&edge, &h.secret, &["carol@example.org"]),
        )
        .await
    };
    let sent = tokio::select! {
        () = waiting => unreachable!("they are held"),
        sent = send => sent,
    };
    assert!(
        sent.is_ok(),
        "the send wasn't delayed by the other tenant's parse work"
    );
    drop((first, tickets));
}
