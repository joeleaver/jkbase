//! The edge end to end against the REAL server side (store + edge router on a Unix socket): API →
//! policy gate → spool → worker → capture, and events back (through the in-memory queue; the
//! poller's own outcomes are in `events.rs`). CI never needs AWS.

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use common::*;
use jkbase_common::mail_edge::*;
use jkbase_control::store::{SETTLING_SECS, SendState};
use jkbase_mail::api::{BODY_GRACE, MIN_BODY_RATE};
use jkbase_mail::backend::capture::Fail;
use jkbase_mail::backend::{DeliveryBackend, Submission, SubmitError};
use jkbase_mail::policy::{PolicyClient, PolicyError, UdsPolicyClient};
use jkbase_mail::spool::Report;
use jkbase_mail::worker::{HOLD_MIN_SECS, HOLD_SECS, HORIZON_SECS, Worker};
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
    assert!(matches!(log[0].state, SendState::Submitted { .. }));
    assert_eq!(log[0].sent["bob@example.org"], got[0].provider_id);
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
        // A project that never got outbound approval: refused at the key check, body unread.
        (
            Some(&unapproved),
            send_body("x@other.example", &["a@b.example"]),
            StatusCode::UNAUTHORIZED,
            "unauthorized",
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
    for stream in ["bulk", "personal"] {
        let body = serde_json::to_vec(&json!({"from": ok_from, "to": ["a@b.example"],
            "subject": "s", "text": "t", "stream": stream}))
        .unwrap();
        let (s, v) = post(&edge.app, "/v1/send", Some(&h.secret), body).await;
        assert_eq!(
            (s, v["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("bad_stream"))
        );
    }
    let (s, _) = post(&edge.app, "/v1/send", Some(&h.secret), b"{".to_vec()).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // A suppressed recipient: deliver once, hard-bounce it through the event queue, refuse.
    send_ok(&edge, &h.secret, &["gone@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let pid = edge.capture.captured()[0].provider_id.clone();
    let bounce = json!({"eventType": "Bounce", "mail": {"messageId": pid, "timestamp": "2026-12-15T10:00:00.000Z"},
        "bounce": {"bounceType": "Permanent", "bouncedRecipients": [{"emailAddress": "gone@example.org"}],
                   "timestamp": "2026-12-15T10:00:00.000Z"}});
    let (_, st) = edge
        .deliver_event(sns_notification("n-bounce", &bounce))
        .await;
    assert_eq!(st.deleted, 1, "{st:?}");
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

/// `t` is `want`, or the few seconds later a slow tick can make it.
fn soon_after(t: u64, want: u64) -> bool {
    (want..want + 10).contains(&t)
}

/// The real client, except the `submitted` and `failed` reports fail (server down) while `down` is
/// set.
struct FlakyReports {
    inner: Arc<UdsPolicyClient>,
    down: AtomicBool,
}

#[async_trait]
impl PolicyClient for FlakyReports {
    async fn key(&self, k: &str) -> Result<KeyResponse, PolicyError> {
        self.inner.key(k).await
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
        if self.down.load(Ordering::SeqCst) {
            return Err(PolicyError::Retryable("HTTP 503".into()));
        }
        self.inner.submitted(s, to, p).await
    }
    async fn failed(&self, s: &str, to: Option<&str>, r: &str) -> Result<(), PolicyError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(PolicyError::Retryable("HTTP 503".into()));
        }
        self.inner.failed(s, to, r).await
    }
    async fn event(&self, e: &ProviderEvent) -> Result<EventOutcome, PolicyError> {
        self.inner.event(e).await
    }
    async fn health(&self) -> Result<(), PolicyError> {
        self.inner.health().await
    }
}

/// (c) The provider accepted a copy but the report didn't land before the crash: after restart only
/// the report is retried — that copy is never submitted twice, and the others still go.
#[tokio::test]
async fn crash_after_provider_accept_never_resubmits() {
    let h = Harness::new().await;
    let flaky = Arc::new(FlakyReports {
        inner: h.policy.clone(),
        down: AtomicBool::new(true),
    });
    let (id, first) = {
        let edge = h.edge_with(flaky, None).await;
        let id = send_ok(&edge, &h.secret, &["a@example.org", "b@example.org"]).await;
        edge.worker.tick(now()).await.unwrap();
        let mut got = edge.capture.captured();
        assert_eq!(got.len(), 1, "nothing more goes until the report lands");
        let first = got.remove(0);
        let env = edge.spool.all().await.unwrap();
        assert_eq!(
            env[0].pending,
            Some(Report::Submitted {
                recipient: first.recipients[0].clone(),
                provider_message_id: first.provider_id.clone(),
            })
        );
        assert_eq!(state(&h.store, &id), SendState::Authorized);
        (id, first)
    };
    let edge = h.edge().await;
    edge.worker.tick(now() + 60).await.unwrap();
    let after = edge.capture.captured();
    assert_eq!(after.len(), 1, "resubmitted after restart");
    assert_ne!(after[0].recipients, first.recipients);
    let rec = send_record(&h.store, &id);
    assert!(matches!(rec.state, SendState::Submitted { .. }));
    assert_eq!(rec.sent[&first.recipients[0]], first.provider_id);
    assert_eq!(rec.sent[&after[0].recipients[0]], after[0].provider_id);
    assert!(edge.spool.all().await.unwrap().is_empty());
}

/// A failure the server couldn't be told about is reported later, not tried again, whether it was
/// one copy's or all of them.
#[tokio::test]
async fn an_unreported_failure_is_only_reported_again() {
    let h = Harness::new().await;
    let flaky = Arc::new(FlakyReports {
        inner: h.policy.clone(),
        down: AtomicBool::new(true),
    });
    let edge = h.edge_with(flaky.clone(), None).await;
    let env = || async { edge.spool.all().await.unwrap().remove(0) };
    let id = send_ok(&edge, &h.secret, &["a@example.org", "b@example.org"]).await;
    let created = env().await.created_unix;

    edge.capture.fail_next(1, Fail::Permanent);
    edge.worker.tick(created).await.unwrap();
    let refused = Report::Refused {
        recipient: "a@example.org".into(),
        reason: "Injected".into(),
    };
    assert_eq!(env().await.pending, Some(refused));
    // Reported at last, and the provider is throttling: b waits, a isn't tried again.
    flaky.down.store(false, Ordering::SeqCst);
    edge.capture.fail_next(1, Fail::Temporary);
    edge.worker.tick(created + 60).await.unwrap();
    assert_eq!(env().await.recipients, ["b@example.org"]);
    assert_eq!(reserved_today(&h.store), 1);

    flaky.down.store(true, Ordering::SeqCst);
    edge.worker.tick(created + HORIZON_SECS).await.unwrap();
    let expired = Report::Failed {
        reason: "expired".into(),
    };
    assert_eq!(env().await.pending, Some(expired));
    flaky.down.store(false, Ordering::SeqCst);
    edge.worker.tick(created + HORIZON_SECS + 60).await.unwrap();
    assert!(edge.capture.captured().is_empty());
    let rec = send_record(&h.store, &id);
    assert!(matches!(rec.state, SendState::Failed { .. }));
    assert_eq!(rec.unsent["a@example.org"], "Injected");
    assert_eq!(rec.unsent["b@example.org"], "expired");
    assert_eq!(reserved_today(&h.store), 0);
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
    assert!(soon_after(env[0].next_attempt_unix, t0 + HOLD_MIN_SECS));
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

/// A lifted pause ends at the provider only later (production, 2026-12-29: what was sent between
/// was refused for good). Mail waits for that, across a restart, and stays put if paused again.
#[tokio::test]
async fn mail_after_a_resume_waits_for_the_provider() {
    let h = Harness::new().await;
    let pause = |on| h.store.set_global_mail_pause(on, "", now()).unwrap();
    provider_paused(&h.store, true);
    pause(true);
    pause(false);
    let edge = h.edge().await;
    let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
    let t = now();
    assert_eq!(edge.worker.tick(t).await.unwrap().deferred, 1);
    pause(true);
    provider_paused(&h.store, false);
    assert_eq!(edge.worker.tick(t + 100).await.unwrap().deferred, 1);
    assert!(edge.capture.captured().is_empty());
    assert_eq!(state(&h.store, &id), SendState::Authorized);
    pause(false);
    drop(edge);
    let edge = h.edge().await;
    assert_eq!(edge.worker.tick(t + 1000).await.unwrap().settled, 1);
    edge.worker.tick(t + 2000).await.unwrap();
    assert_eq!(edge.capture.captured().len(), 1);
    assert!(matches!(state(&h.store, &id), SendState::Submitted { .. }));
}

/// A pause overtakes a copy on its way to the provider: refused there, it goes once, later.
#[tokio::test]
async fn a_copy_overtaken_by_a_pause_goes_later() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let id = send_ok(&edge, &h.secret, &["a@example.org", "b@example.org"]).await;
    let provider = Arc::new(Overtaken(h.store.clone()));
    let w = Worker::new(edge.spool.clone(), h.policy.clone(), provider);
    let t = now();
    assert_eq!(w.tick(t).await.unwrap().deferred, 1);
    assert_eq!(state(&h.store, &id), SendState::Authorized);
    h.store.unpause_mail_outbound(PROJECT, None, now()).unwrap();
    provider_paused(&h.store, false);
    assert_eq!(edge.worker.tick(t + 100).await.unwrap().settled, 1);
    assert_eq!(edge.capture.captured().len(), 2);
    assert!(matches!(state(&h.store, &id), SendState::Submitted { .. }));
}

/// Right after a pause's end or an identity's making the provider may refuse what it takes moments
/// later. Such a copy is tried again, across a restart, behind the others; one it goes on refusing
/// fails with the provider's code within minutes.
#[tokio::test]
async fn a_refusal_right_after_a_change_is_tried_again() {
    let h = Harness::new().await;
    let changed = |at| {
        let id = h.store.get_mail_outbound(PROJECT).unwrap().unwrap().mail_id;
        let mut p = h.store.get_mail_provisioned(&id).unwrap().unwrap();
        p.identities.get_mut(HOST).unwrap().changed_unix = Some(at);
        h.store.put_mail_provisioned(&p).unwrap();
    };
    changed(now());
    let edge = h.edge().await;
    let id = send_ok(&edge, &h.secret, &["a@example.org", "b@example.org"]).await;
    let t = now();
    edge.capture.fail_next(1, Fail::NotVerified);
    assert_eq!(edge.worker.tick(t).await.unwrap().deferred, 1);
    let env = edge.spool.all().await.unwrap().remove(0);
    assert_eq!(env.recipients, ["b@example.org", "a@example.org"]);
    assert!(soon_after(env.next_attempt_unix, t + HOLD_MIN_SECS));
    drop(edge);
    let edge = h.edge().await;
    edge.capture.fail_next(1, Fail::Permanent);
    assert_eq!(edge.worker.tick(t + 100).await.unwrap().deferred, 1);
    assert_eq!(edge.worker.tick(t + 300).await.unwrap().settled, 1);
    edge.worker.tick(t + 900).await.unwrap();
    assert_eq!(edge.capture.captured().len(), 2);
    let rec = send_record(&h.store, &id);
    assert!(matches!(rec.state, SendState::Submitted { .. }) && rec.waiting.is_none());

    // The change is past: the domain is broken.
    let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
    edge.capture.fail_next(2, Fail::NotVerified);
    assert_eq!(edge.worker.tick(now()).await.unwrap().deferred, 1);
    changed(now() - SETTLING_SECS);
    assert_eq!(edge.worker.tick(t + 100).await.unwrap().settled, 1);
    let s = state(&h.store, &id);
    assert!(
        matches!(&s, SendState::Failed { reason, .. } if reason == "Injected"),
        "{s:?}"
    );
}

/// A recipient who hard-bounces while a send waits isn't mailed; the others are, spelled as sent.
#[tokio::test]
async fn a_recipient_suppressed_while_queued_is_not_mailed() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let first = send_ok(&edge, &h.secret, &["gone@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let provider_id = edge.capture.captured()[0].provider_id.clone();

    let to = ["Ann@Example.org", "Gone@example.org", "bob@example.org"];
    let id = send_ok(&edge, &h.secret, &to).await;
    let bounce = ProviderEvent {
        notification_id: "n1".into(),
        provider_message_id: provider_id,
        kind: ProviderEventKind::Bounce {
            permanent: true,
            recipients: vec!["gone@example.org".into()],
        },
        timestamp: now(),
        said: Default::default(),
    };
    h.store.apply_mail_event(&bounce, now()).unwrap();

    edge.worker.tick(now()).await.unwrap();
    let sent = edge.capture.captured();
    assert_eq!(sent.len(), 3);
    let mut got = [&sent[1].recipients[..], &sent[2].recipients[..]].concat();
    got.sort();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(
        got[0].starts_with("Ann@") && got[1].starts_with("bob@"),
        "{got:?}"
    );
    let rec = send_record(&h.store, &id);
    assert!(matches!(rec.state, SendState::Submitted { .. }));
    assert_eq!(rec.suppressed, ["gone@example.org"]);
    assert_ne!(first, id);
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
    let t1 = env[0].next_attempt_unix;
    assert!(env[0].attempts == 1 && soon_after(t1, t0 + 30));
    edge.worker.tick(t1).await.unwrap();
    let env = edge.spool.all().await.unwrap();
    let t2 = env[0].next_attempt_unix;
    assert!(env[0].attempts == 2 && soon_after(t2, t1 + 60));
    edge.worker.tick(t2).await.unwrap();
    assert_eq!(edge.capture.captured().len(), 1);
    assert!(matches!(state(&h.store, &id), SendState::Submitted { .. }));
    assert_eq!(reserved_today(&h.store), 1);

    edge.capture.fail_next(2, Fail::Permanent);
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

/// A client that stops sending is cut off once it falls behind the minimum rate, not after the
/// whole two-minute body deadline, and its bytes go back to the pool.
#[tokio::test]
async fn stalled_body_is_cut_off_at_the_minimum_rate() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    // The key is known (and cached) before the clock is paused: the lookup is real socket I/O.
    send_ok(&edge, &h.secret, &["bob@example.org"]).await;
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let sent = 8 << 10;
    let (s, v) = post_from(
        &edge.app,
        "/v1/send",
        Some(&h.secret),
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
    assert_eq!(edge.state.sends.used(), 0);
}
