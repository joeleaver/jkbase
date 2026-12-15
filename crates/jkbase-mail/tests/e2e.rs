//! The edge end to end against the REAL server side (store + edge router on a Unix socket): API →
//! policy gate → spool → worker → capture, and events back. CI never needs AWS.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use common::*;
use jkbase_common::mail_edge::*;
use jkbase_control::store::SendState;
use jkbase_mail::api::{BODY_GRACE, MIN_BODY_RATE, Pool, PoolLimits};
use jkbase_mail::backend::capture::Fail;
use jkbase_mail::backend::{DeliveryBackend, Submission, SubmitError};
use jkbase_mail::policy::{PolicyClient, PolicyError, UdsPolicyClient};
use jkbase_mail::worker::{HOLD_SECS, HORIZON_SECS};
use serde_json::json;

fn state(store: &jkbase_control::store::Store, id: &str) -> SendState {
    send_record(store, id).state
}

/// (a) A JSON send is captured with the server's tenancy; the log shows it Submitted.
#[tokio::test]
async fn json_send_is_captured_and_logged() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let (s, v) = post(
        &edge.app,
        "/v1/send",
        Some(&h.secret),
        send_body(
            "receipts@acme.example",
            &["Bob@Example.org", "bob@example.org"],
        ),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let mid = v["message_id"].as_str().unwrap();
    assert!(
        mid.starts_with("msg_") && mid.ends_with("@acme.example"),
        "{mid}"
    );
    // Spooled before 202, nothing sent yet.
    assert_eq!(edge.spool.all().await.unwrap().len(), 1);
    assert!(edge.capture.captured().is_empty());

    let stats = edge.worker.tick(now()).await.unwrap();
    assert_eq!(stats.settled, 1);
    let got = edge.capture.captured();
    assert_eq!(got.len(), 1);
    let o = h.store.get_mail_outbound(PROJECT).unwrap().unwrap();
    let tenant = format!("prj-{}-tx", o.mail_id);
    assert_eq!(got[0].provider_tenant, tenant);
    assert_eq!(got[0].configuration_set, tenant);
    assert_eq!(got[0].from, "receipts@acme.example");
    assert_eq!(got[0].recipients, vec!["Bob@Example.org"]);
    let raw = String::from_utf8_lossy(&got[0].raw);
    assert!(raw.contains(&format!("Message-ID: <{mid}>")), "{raw}");

    let log = h.store.list_mail_sends(PROJECT, 10, false).unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].send_id, id);
    assert!(matches!(&log[0].state,
        SendState::Submitted { provider_message_id, .. } if *provider_message_id == got[0].provider_id));
    assert!(edge.spool.all().await.unwrap().is_empty());
    assert_eq!(edge.spool.queued_bytes(PROJECT), 0);
    // The capture directory has the message and its sidecar.
    let dir = h.dir.path().join("capture");
    assert!(dir.join(format!("{}.eml", got[0].provider_id)).exists());
    assert!(dir.join(format!("{}.json", got[0].provider_id)).exists());
}

/// (b) Refusals answer the gate's status and capture nothing.
#[tokio::test]
async fn refusals_capture_nothing() {
    let h = Harness::new().await;
    let unapproved = sender(&h.store, "p2", "t2", "other.example", false);
    let edge = h.edge().await;
    let ok_from = "receipts@acme.example";

    let cases: Vec<(Option<&str>, Vec<u8>, StatusCode, &str)> = vec![
        // From outside the verified domain (and one another project verified).
        (
            Some(&h.secret),
            send_body("x@evil.example", &["a@b.example"]),
            StatusCode::FORBIDDEN,
            "from_not_allowed",
        ),
        (
            Some(&h.secret),
            send_body("x@other.example", &["a@b.example"]),
            StatusCode::FORBIDDEN,
            "from_not_allowed",
        ),
        // A project that never got outbound approval.
        (
            Some(&unapproved),
            send_body("x@other.example", &["a@b.example"]),
            StatusCode::FORBIDDEN,
            "not_approved",
        ),
        // Well-formed but unknown key; malformed and missing never reach the server.
        (
            Some("jkmk_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            send_body(ok_from, &["a@b.example"]),
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ),
        (
            Some("not-a-key"),
            send_body(ok_from, &["a@b.example"]),
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ),
        (
            None,
            send_body(ok_from, &["a@b.example"]),
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ),
    ];
    for (key, body, want, code) in cases {
        let (s, v) = post(&edge.app, "/v1/send", key, body).await;
        assert_eq!((s, v["code"].as_str()), (want, Some(code)), "{v}");
    }
    // Unknown stream, bad JSON.
    let body = serde_json::to_vec(&json!({"from": ok_from, "to": ["a@b.example"],
        "subject": "s", "text": "t", "stream": "bulk"}))
    .unwrap();
    let (s, v) = post(&edge.app, "/v1/send", Some(&h.secret), body).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("bad_stream"))
    );
    let (s, _) = post(&edge.app, "/v1/send", Some(&h.secret), b"{".to_vec()).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // A suppressed recipient: deliver once, hard-bounce it through the real SNS route, refuse.
    send_ok(&edge, &h.secret, &["gone@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let pid = edge.capture.captured()[0].provider_id.clone();
    let bounce = json!({"eventType": "Bounce", "mail": {"messageId": pid, "timestamp": "2026-12-15T10:00:00.000Z"},
        "bounce": {"bounceType": "Permanent", "bouncedRecipients": [{"emailAddress": "gone@example.org"}],
                   "timestamp": "2026-12-15T10:00:00.000Z"}});
    let (s, _) = post(
        &edge.app,
        "/_provider/ses",
        None,
        sns_notification("n-bounce", &bounce),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = post(
        &edge.app,
        "/v1/send",
        Some(&h.secret),
        send_body(ok_from, &["ok@example.org", "GONE@example.org"]),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("suppressed")),
        "{v}"
    );

    // Only the one legitimate send was ever spooled or captured.
    edge.worker.tick(now()).await.unwrap();
    assert_eq!(edge.capture.captured().len(), 1);
    assert_eq!(
        h.store.list_mail_sends(PROJECT, 10, false).unwrap().len(),
        1
    );
    assert!(h.store.list_mail_sends("p2", 10, false).unwrap().is_empty());
}

/// Blocks in `submit` until aborted, telling the test it got there.
struct StuckBackend(Arc<tokio::sync::Notify>);

#[async_trait]
impl DeliveryBackend for StuckBackend {
    async fn submit(&self, _: &Submission<'_>) -> Result<String, SubmitError> {
        self.0.notify_one();
        std::future::pending().await
    }
}

/// (c) Kill the worker mid-submit; a new process on the same spool delivers exactly once.
#[tokio::test]
async fn crash_before_submit_delivers_once_after_restart() {
    let h = Harness::new().await;
    let id = {
        let entered = Arc::new(tokio::sync::Notify::new());
        let edge = h
            .edge_with(
                h.policy.clone(),
                Some(Arc::new(StuckBackend(entered.clone()))),
            )
            .await;
        let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
        let w = edge.worker.clone();
        let t = tokio::spawn(async move { w.tick(now()).await });
        entered.notified().await;
        t.abort();
        let _ = t.await;
        id
        // `edge` dropped here: the process is gone, its spool files stay.
    };
    let edge = h.edge().await;
    assert_eq!(edge.spool.all().await.unwrap().len(), 1);
    assert_eq!(state(&h.store, &id), SendState::Authorized);
    edge.worker.tick(now()).await.unwrap();
    edge.worker.tick(now() + 60).await.unwrap();
    assert_eq!(edge.capture.captured().len(), 1);
    assert!(matches!(state(&h.store, &id), SendState::Submitted { .. }));
    assert!(edge.spool.all().await.unwrap().is_empty());
}

/// The real client, except the `submitted` report fails (server down) while `down` is set.
struct FlakySubmitted {
    inner: Arc<UdsPolicyClient>,
    down: AtomicBool,
}

#[async_trait]
impl PolicyClient for FlakySubmitted {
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
        if self.down.load(Ordering::SeqCst) {
            return Err(PolicyError::Retryable("HTTP 503".into()));
        }
        self.inner.submitted(s, p).await
    }
    async fn failed(&self, s: &str, r: &str) -> Result<(), PolicyError> {
        self.inner.failed(s, r).await
    }
    async fn event(&self, e: &ProviderEvent) -> Result<EventOutcome, PolicyError> {
        self.inner.event(e).await
    }
}

/// (c) The provider accepted it but the report didn't land before the crash: after restart only
/// the report is retried — the message is never submitted twice.
#[tokio::test]
async fn crash_after_provider_accept_never_resubmits() {
    let h = Harness::new().await;
    let flaky = Arc::new(FlakySubmitted {
        inner: h.policy.clone(),
        down: AtomicBool::new(true),
    });
    let (id, first) = {
        let edge = h.edge_with(flaky, None).await;
        let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
        edge.worker.tick(now()).await.unwrap();
        let got = edge.capture.captured();
        assert_eq!(got.len(), 1);
        let env = edge.spool.all().await.unwrap();
        assert_eq!(
            env[0].submitted.as_deref(),
            Some(got[0].provider_id.as_str())
        );
        assert_eq!(state(&h.store, &id), SendState::Authorized);
        (id, got[0].provider_id.clone())
    };
    let edge = h.edge().await;
    edge.worker.tick(now() + 60).await.unwrap();
    assert!(
        edge.capture.captured().is_empty(),
        "resubmitted after restart"
    );
    assert!(matches!(state(&h.store, &id),
        SendState::Submitted { provider_message_id, .. } if provider_message_id == first));
    assert!(edge.spool.all().await.unwrap().is_empty());
}

/// (d) An admin pause holds spooled mail; unpausing releases it.
#[tokio::test]
async fn pause_holds_spooled_mail() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
    h.store
        .pause_mail_outbound(PROJECT, None, "investigating", now())
        .unwrap();
    let t0 = now();
    let stats = edge.worker.tick(t0).await.unwrap();
    assert_eq!(stats.deferred, 1);
    assert!(edge.capture.captured().is_empty());
    let env = edge.spool.all().await.unwrap();
    assert_eq!(env[0].next_attempt_unix, t0 + HOLD_SECS);
    // Not due yet; then due and still paused.
    assert_eq!(edge.worker.tick(t0 + 10).await.unwrap().deferred, 0);
    edge.worker.tick(t0 + HOLD_SECS).await.unwrap();
    assert!(edge.capture.captured().is_empty());
    assert_eq!(state(&h.store, &id), SendState::Authorized);

    h.store.unpause_mail_outbound(PROJECT, None, now()).unwrap();
    edge.worker.tick(t0 + 2 * HOLD_SECS).await.unwrap();
    assert_eq!(edge.capture.captured().len(), 1);
    assert!(matches!(state(&h.store, &id), SendState::Submitted { .. }));
}

/// (d) A hold still expires at the horizon.
#[tokio::test]
async fn held_mail_expires_at_the_horizon() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
    h.store
        .pause_mail_outbound(PROJECT, None, "x", now())
        .unwrap();
    let created = edge.spool.all().await.unwrap()[0].created_unix;
    edge.worker.tick(created + HORIZON_SECS - 1).await.unwrap();
    assert_eq!(
        edge.spool.all().await.unwrap()[0].next_attempt_unix,
        created + HORIZON_SECS
    );
    edge.worker.tick(created + HORIZON_SECS).await.unwrap();
    assert!(
        matches!(state(&h.store, &id), SendState::Failed { reason, .. } if reason == "expired")
    );
    assert!(edge.spool.all().await.unwrap().is_empty());
    assert!(edge.capture.captured().is_empty());
}

/// (e) A temporary failure backs off and retries; a permanent one fails and returns the
/// reservation.
#[tokio::test]
async fn temporary_retries_permanent_fails() {
    let h = Harness::new().await;
    let edge = h.edge().await;

    edge.capture.fail_next(2, Fail::Temporary);
    let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
    let t0 = now();
    edge.worker.tick(t0).await.unwrap();
    let env = edge.spool.all().await.unwrap();
    assert_eq!((env[0].attempts, env[0].next_attempt_unix), (1, t0 + 30));
    edge.worker.tick(t0 + 30).await.unwrap();
    let env = edge.spool.all().await.unwrap();
    assert_eq!(
        (env[0].attempts, env[0].next_attempt_unix),
        (2, t0 + 30 + 60)
    );
    edge.worker.tick(t0 + 90).await.unwrap();
    assert_eq!(edge.capture.captured().len(), 1);
    assert!(matches!(state(&h.store, &id), SendState::Submitted { .. }));
    assert_eq!(reserved_today(&h.store), 1);

    edge.capture.fail_next(1, Fail::Permanent);
    let id2 = send_ok(&edge, &h.secret, &["b@example.org", "c@example.org"]).await;
    assert_eq!(reserved_today(&h.store), 3);
    edge.worker.tick(t0 + 100).await.unwrap();
    assert!(
        matches!(state(&h.store, &id2), SendState::Failed { reason, .. } if reason == "Injected")
    );
    assert_eq!(reserved_today(&h.store), 1, "reservation not returned");
    assert_eq!(edge.capture.captured().len(), 1);
    assert!(edge.spool.all().await.unwrap().is_empty());
}

/// (f) An event naming a provider id we never issued is `unknown` and changes nothing.
#[tokio::test]
async fn unknown_provider_id_changes_nothing() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let before = format!("{:?}", send_record(&h.store, &id));

    let complaint = |pid: &str| {
        json!({"eventType": "Complaint", "mail": {"messageId": pid, "timestamp": "2026-12-15T10:00:00.000Z"},
        "complaint": {"complainedRecipients": [{"emailAddress": "a@example.org"}],
                      "timestamp": "2026-12-15T10:00:00.000Z"}})
    };
    let (s, _) = post(
        &edge.app,
        "/_provider/ses",
        None,
        sns_notification("n-foreign", &complaint("never-issued-0001")),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let out = h
        .policy
        .event(&ProviderEvent {
            notification_id: "n-direct".into(),
            provider_message_id: "never-issued-0002".into(),
            kind: ProviderEventKind::Complaint {
                recipients: vec!["a@example.org".into()],
            },
            timestamp: now(),
        })
        .await
        .unwrap();
    assert_eq!(out, EventOutcome::Unknown);
    assert_eq!(format!("{:?}", send_record(&h.store, &id)), before);
    assert!(h.store.list_mail_suppressions(PROJECT).unwrap().is_empty());
    // And the project can still send to that address.
    send_ok(&edge, &h.secret, &["a@example.org"]).await;

    // A body for another topic never reaches the server.
    let mut forged: serde_json::Value =
        serde_json::from_slice(&sns_notification("n-x", &complaint("p"))).unwrap();
    forged["TopicArn"] = json!("arn:aws:sns:ca-central-1:999999999999:attacker");
    let (s, _) = post(
        &edge.app,
        "/_provider/ses",
        None,
        serde_json::to_vec(&forged).unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

/// (g) The per-project queued-bytes ceiling: over it is 429 and the reservation goes back.
#[tokio::test]
async fn spool_cap_is_enforced() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    let queued = edge.spool.queued_bytes(PROJECT);
    assert!(queued > 0);
    // Room for a few more bytes, not for another message of the same size. The ceiling is the
    // server's, read on every authorize.
    let mut q = h.store.get_quota(PROJECT).unwrap();
    q.mail_queued_bytes_max = queued + 10;
    h.store.set_quota(PROJECT, &q).unwrap();
    let (s, v) = post(
        &edge.app,
        "/v1/send",
        Some(&h.secret),
        send_body("receipts@acme.example", &["b@example.org"]),
    )
    .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("queue_full")),
        "{v}"
    );
    // The refused send is in the log as Released (same-second sends aren't ordered).
    let log = h.store.list_mail_sends(PROJECT, 10, false).unwrap();
    let released = log
        .iter()
        .filter(|r| matches!(r.state, SendState::Released { .. }))
        .count();
    assert_eq!((log.len(), released), (2, 1), "{log:?}");
    assert_eq!(reserved_today(&h.store), 1);
    assert_eq!(edge.spool.all().await.unwrap().len(), 1);

    // Draining the queue makes room again.
    edge.worker.tick(now()).await.unwrap();
    assert_eq!(edge.spool.queued_bytes(PROJECT), 0);
    send_ok(&edge, &h.secret, &["b@example.org"]).await;
}

/// Releases recorded by a crash (body with no envelope) are given back by the next worker.
#[tokio::test]
async fn orphaned_body_reservation_is_released() {
    let h = Harness::new().await;
    let id = {
        let edge = h.edge().await;
        let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
        // Simulate a crash between the body write and the envelope commit.
        let env = edge.spool.all().await.unwrap().remove(0);
        let body = edge.spool.read_body(&id).await.unwrap();
        edge.spool.remove(&env).await.unwrap();
        std::fs::write(h.spool_dir().join("bodies").join(&id), body).unwrap();
        id
    };
    let edge = h.edge().await;
    let stats = edge.worker.tick(now()).await.unwrap();
    assert_eq!(stats.releases, 1);
    assert!(matches!(state(&h.store, &id), SendState::Released { .. }));
    assert_eq!(reserved_today(&h.store), 0);
    assert!(edge.capture.captured().is_empty());
}

/// Connections that send nothing hold nothing. (Send slots taken before the body let 16 such
/// sockets under fake keys refuse every real send.)
#[tokio::test]
async fn stalled_senders_hold_nothing() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let stalled: Vec<_> = (0..64)
        .map(|i| {
            post_from(
                &edge.app,
                "/v1/send",
                Some("jkmk_not_a_real_key"),
                &format!("198.51.100.{i}"),
                stalled_body(0),
            )
        })
        .collect();
    tokio::task::yield_now().await;
    assert_eq!(edge.state.anon_sends.used(), 0);
    send_ok(&edge, &h.secret, &["bob@example.org"]).await;
    stalled.iter().for_each(|t| t.abort());
}

/// Junk under fake keys is bounded per client address, and however much there is it can't touch
/// a tenant the server has authorized before: that tenant's sends come from their own pool.
#[tokio::test]
async fn fake_key_bytes_are_bounded_and_cant_crowd_out_tenants() {
    let h = Harness::new().await;
    let small = PoolLimits {
        total_bytes: 64 << 10,
        client_bytes: 32 << 10,
        client_requests: 4,
        process_bytes: 1 << 20,
    };
    let edge = h
        .edge_tuned(h.policy.clone(), None, |st| {
            st.anon_sends = Pool::new(small);
        })
        .await;
    // The tenant's first send (key not yet known) goes through the anonymous pool.
    send_ok(&edge, &h.secret, &["bob@example.org"]).await;

    let junk = |ip: &str, n: usize| {
        post_from(
            &edge.app,
            "/v1/send",
            Some("jkmk_fake"),
            ip,
            stalled_body(n),
        )
    };
    let held = [junk("192.0.2.1", 32 << 10), junk("192.0.2.2", 32 << 10)];
    while edge.state.anon_sends.used() < 64 << 10 {
        tokio::task::yield_now().await;
    }
    // Over its own share: 429. The pool is full: 503. Neither waits.
    let (s, v) = junk("192.0.2.1", 1).await.unwrap();
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("too_many_requests"))
    );
    let (s, v) = junk("192.0.2.3", 1).await.unwrap();
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("busy"))
    );
    assert_eq!(edge.state.anon_sends.used(), 64 << 10);

    // The known tenant isn't in that pool.
    send_ok(&edge, &h.secret, &["carol@example.org"]).await;
    held.iter().for_each(|t| t.abort());
}

/// A client that stops sending is cut off once it falls behind the minimum rate, not after the
/// whole two-minute body deadline, and its bytes go back to the pool.
#[tokio::test]
async fn stalled_body_is_cut_off_at_the_minimum_rate() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let sent = 8 << 10;
    let (s, v) = post_from(
        &edge.app,
        "/v1/send",
        Some("jkmk_fake"),
        "192.0.2.9",
        stalled_body(sent),
    )
    .await
    .unwrap();
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::REQUEST_TIMEOUT, Some("timeout"))
    );
    // 10 s of grace + the 1 s its 8 KiB earned at 8 KiB/s.
    let earned = Duration::from_secs(sent as u64 / MIN_BODY_RATE);
    let due = BODY_GRACE + earned;
    let took = start.elapsed();
    assert!(
        took >= due && took < due + Duration::from_millis(10),
        "{took:?}"
    );
    assert_eq!(edge.state.anon_sends.used(), 0);
}

/// A verified notification carrying SES's topic-setup notice is acknowledged; any other verified
/// message that isn't a readable event is refused (and logged as an error), never acknowledged.
#[tokio::test]
async fn only_the_known_setup_notice_is_acknowledged() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let notice = jkbase_mail::sns::SES_TOPIC_VALIDATED;
    let (s, _) = post(
        &edge.app,
        "/_provider/ses",
        None,
        sns_notification_raw("n-setup", notice),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    for (i, m) in [
        "Successfully validated SNS topic for Amazon SES event publishing",
        "Your SES event format has changed.",
        r#"{"eventKind":"Bounce"}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let (s, _) = post(
            &edge.app,
            "/_provider/ses",
            None,
            sns_notification_raw(&format!("n-odd-{i}"), m),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{m}");
    }
}
