//! One copy per recipient, end to end against the real server side: each recipient's copy is its
//! own submission, with its own id, outcome and complaint.

use crate::common;

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use jkbase_common::mail_edge::{
    AuthorizeRequest, AuthorizeResponse, CheckResponse, EventOutcome, KeyResponse, ProviderEvent,
};
use jkbase_control::store::{SendState, Store};
use jkbase_mail::backend::capture::{CaptureBackend, Captured, Fail};
use jkbase_mail::backend::{DeliveryBackend, Submission, SubmitError};
use jkbase_mail::policy::{PolicyClient, PolicyError, UdsPolicyClient};
use jkbase_mail::worker::{
    BACKOFF_BASE_SECS, COPIES_PER_TURN, DEFAULT_CONCURRENCY, HOLD_SECS, HORIZON_SECS, Worker,
};
use serde_json::json;

/// Who got a copy, in order. Panics if any submission went to more than one person.
fn sent_to(got: &[Captured]) -> Vec<&str> {
    got.iter()
        .map(|c| match &c.recipients[..] {
            [one] => one.as_str(),
            many => panic!("one submission to {many:?}"),
        })
        .collect()
}

fn distinct(v: &[&str]) -> usize {
    v.iter().collect::<BTreeSet<_>>().len()
}

/// Everyone gets the same message in a submission of their own, and a complaint that names them
/// all (as SES's do) blocks only the person whose copy it was.
#[tokio::test]
async fn a_complaint_blocks_only_the_person_who_complained() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let to = ["ann@example.org", "bob@example.org", "cat@example.org"];
    let id = send_ok(&edge, &h.secret, &to).await;
    assert_eq!(edge.worker.tick(now()).await.unwrap().settled, 1);
    let got = edge.capture.captured();
    assert_eq!(sent_to(&got), to);
    assert!(got.iter().all(|c| c.raw == got[0].raw));
    let headers = String::from_utf8_lossy(&got[0].raw).into_owned();
    assert!(to.iter().all(|t| headers.contains(t)), "{headers}");
    let rec = send_record(&h.store, &id);
    assert!(matches!(rec.state, SendState::Submitted { .. }));
    assert_eq!(rec.sent.len(), 3);

    let complaint = |feedback: &str| {
        let all: Vec<_> = to.iter().map(|t| json!({"emailAddress": t})).collect();
        json!({"eventType": "Complaint",
            "mail": {"messageId": got[1].provider_id, "timestamp": "2026-12-15T10:00:00.000Z"},
            "complaint": {"complaintFeedbackType": feedback, "complainedRecipients": all,
                          "timestamp": "2026-12-15T10:00:00.000Z"}})
    };
    let suppressed = || {
        let v = h.store.list_mail_suppressions(PROJECT).unwrap();
        v.into_iter().map(|s| s.address).collect::<Vec<_>>()
    };
    // Somebody marking it "not spam" is not a complaint.
    let ev = sns_notification("n1", &complaint("not-spam"));
    assert_eq!(edge.deliver_event(ev).await.1.deleted, 1);
    assert!(suppressed().is_empty());
    let ev = sns_notification("n2", &complaint("abuse"));
    assert_eq!(edge.deliver_event(ev).await.1.deleted, 1);
    assert_eq!(suppressed(), ["bob@example.org"]);
}

/// A copy the provider refuses for good costs nobody else theirs.
#[tokio::test]
async fn one_refused_copy_does_not_stop_the_others() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    edge.capture.fail_next(1, Fail::Permanent);
    let id = send_ok(&edge, &h.secret, &["a@example.org", "b@example.org"]).await;
    assert_eq!(edge.worker.tick(now()).await.unwrap().settled, 1);
    assert_eq!(sent_to(&edge.capture.captured()), ["b@example.org"]);
    let rec = send_record(&h.store, &id);
    assert!(matches!(rec.state, SendState::Submitted { .. }));
    assert_eq!(rec.unsent["a@example.org"], "Injected");
    assert_eq!(reserved_today(&h.store), 1);
}

/// Accepts one copy, then fails until told otherwise.
struct OneThenThrottled {
    inner: Arc<CaptureBackend>,
}

#[async_trait]
impl DeliveryBackend for OneThenThrottled {
    async fn submit(&self, s: &Submission<'_>) -> Result<String, SubmitError> {
        let r = self.inner.submit(s).await;
        if r.is_ok() {
            self.inner.fail_next(1, Fail::Temporary);
        }
        r
    }
}

/// A throttle partway through: only those still waiting are retried, the wait starts over each
/// time one gets through, and at the horizon the rest fail while those sent stay sent.
#[tokio::test]
async fn a_throttle_midway_resends_to_nobody() {
    let h = Harness::new().await;
    let capture = Arc::new(CaptureBackend::in_memory());
    let backend = Arc::new(OneThenThrottled {
        inner: capture.clone(),
    });
    let edge = h.edge_with(h.policy.clone(), Some(backend)).await;
    let to = ["a@example.org", "b@example.org", "c@example.org"];
    let id = send_ok(&edge, &h.secret, &to).await;
    let created = edge.spool.all().await.unwrap()[0].created_unix;
    let mut t = created;
    for n in 1..=2 {
        assert_eq!(edge.worker.tick(t).await.unwrap().deferred, 1);
        assert_eq!(capture.captured().len(), n);
        let env = edge.spool.all().await.unwrap().remove(0);
        assert_eq!(env.recipients.len(), 3 - n);
        // The first backoff each time (an accept resets it), plus what the tick itself took.
        let wait = env.next_attempt_unix - t;
        assert!(
            (BACKOFF_BASE_SECS..2 * BACKOFF_BASE_SECS).contains(&wait),
            "{wait}"
        );
        t = env.next_attempt_unix;
    }
    let got = capture.captured();
    // The one that was throttled goes to the back.
    assert_eq!(sent_to(&got), ["a@example.org", "c@example.org"]);
    assert_eq!(send_record(&h.store, &id).state, SendState::Authorized);

    edge.worker.tick(created + HORIZON_SECS).await.unwrap();
    assert_eq!(capture.captured().len(), 2);
    let rec = send_record(&h.store, &id);
    assert!(matches!(rec.state, SendState::Submitted { .. }));
    assert_eq!(rec.unsent["b@example.org"], "expired");
    assert_eq!(reserved_today(&h.store), 2);
    assert!(edge.spool.all().await.unwrap().is_empty());
}

/// Pauses the project as soon as the provider has taken one copy.
struct PausesAfterOne {
    inner: Arc<CaptureBackend>,
    store: Store,
}

#[async_trait]
impl DeliveryBackend for PausesAfterOne {
    async fn submit(&self, s: &Submission<'_>) -> Result<String, SubmitError> {
        let r = self.inner.submit(s).await;
        if self.inner.captured().len() == 1 {
            self.store
                .pause_mail_outbound(PROJECT, None, "abuse", now())
                .unwrap();
        }
        r
    }
}

/// A pause that lands mid-message stops the copies that haven't gone.
#[tokio::test]
async fn a_pause_stops_the_remaining_copies() {
    let h = Harness::new().await;
    let capture = Arc::new(CaptureBackend::in_memory());
    let backend = Arc::new(PausesAfterOne {
        inner: capture.clone(),
        store: h.store.clone(),
    });
    let edge = h.edge_with(h.policy.clone(), Some(backend)).await;
    send_ok(&edge, &h.secret, &["a@example.org", "b@example.org"]).await;
    let t = now();
    assert_eq!(edge.worker.tick(t).await.unwrap().deferred, 1);
    assert_eq!(sent_to(&capture.captured()), ["a@example.org"]);
    h.store.unpause_mail_outbound(PROJECT, None, now()).unwrap();
    edge.worker.tick(t + HOLD_SECS).await.unwrap();
    assert_eq!(
        sent_to(&capture.captured()),
        ["a@example.org", "b@example.org"]
    );
}

/// A message to many people takes turns with everyone else's mail, and still reaches each once.
#[tokio::test]
async fn a_long_list_is_sent_in_turns() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let n = COPIES_PER_TURN + 3;
    let to: Vec<String> = (0..n).map(|i| format!("u{i}@example.org")).collect();
    let to: Vec<&str> = to.iter().map(String::as_str).collect();
    let id = send_ok(&edge, &h.secret, &to).await;
    let t = now();
    let stats = edge.worker.tick(t).await.unwrap();
    assert_eq!((stats.unfinished, stats.settled), (1, 0));
    assert_eq!(edge.capture.captured().len(), COPIES_PER_TURN);
    // Due again at once, not after a backoff.
    let stats = edge.worker.tick(t).await.unwrap();
    assert_eq!((stats.unfinished, stats.settled), (0, 1));
    let got = edge.capture.captured();
    assert_eq!((got.len(), distinct(&sent_to(&got))), (n, n));
    assert_eq!(send_record(&h.store, &id).sent.len(), n);
}

/// When each copy is slow, a message's turn ends early; `run` comes straight back to it instead of
/// waiting for its next poll.
#[tokio::test]
async fn a_slow_turn_ends_early_and_resumes_at_once() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let to: Vec<String> = (0..30).map(|i| format!("u{i}@example.org")).collect();
    let to: Vec<&str> = to.iter().map(String::as_str).collect();
    let id = send_ok(&edge, &h.secret, &to).await;
    let worker = Worker::new(edge.spool.clone(), h.policy.clone(), edge.capture.clone())
        .with_turn_max(Duration::ZERO);
    let stats = worker.tick(now()).await.unwrap();
    assert_eq!((stats.unfinished, edge.capture.captured().len()), (1, 1));
    // 29 turns are left: at one a second that's half a minute.
    let running = tokio::spawn(worker.clone().run());
    tokio::time::timeout(Duration::from_secs(15), async {
        while send_record(&h.store, &id).state == SendState::Authorized {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("waited for the poll between turns");
    worker.stop();
    running.await.unwrap();
    assert_eq!(edge.capture.captured().len(), 30);
}

/// Told to stop while its first copy is with the provider.
struct StopsMidCopy {
    inner: Arc<CaptureBackend>,
    worker: OnceLock<Worker>,
}

#[async_trait]
impl DeliveryBackend for StopsMidCopy {
    async fn submit(&self, s: &Submission<'_>) -> Result<String, SubmitError> {
        self.worker.get().unwrap().stop();
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.inner.submit(s).await
    }
}

/// Stopping finishes the copy in hand, starts no other, and leaves the rest to the next process.
#[tokio::test]
async fn stopping_finishes_the_copy_in_hand() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let id = send_ok(&edge, &h.secret, &["a@example.org", "b@example.org"]).await;
    let backend = Arc::new(StopsMidCopy {
        inner: edge.capture.clone(),
        worker: OnceLock::new(),
    });
    let worker = Worker::new(edge.spool.clone(), h.policy.clone(), backend.clone());
    assert!(backend.worker.set(worker.clone()).is_ok());
    tokio::time::timeout(Duration::from_secs(15), worker.run())
        .await
        .expect("run didn't return");
    assert_eq!(sent_to(&edge.capture.captured()), ["a@example.org"]);
    let rec = send_record(&h.store, &id);
    assert_eq!(
        rec.sent["a@example.org"],
        edge.capture.captured()[0].provider_id
    );

    edge.worker.tick(now() + 1).await.unwrap();
    assert_eq!(
        sent_to(&edge.capture.captured()),
        ["a@example.org", "b@example.org"]
    );
}

/// Stops the worker while the server is answering `check` for the first copy.
struct StopsInCheck {
    inner: Arc<UdsPolicyClient>,
    worker: OnceLock<Worker>,
}

#[async_trait]
impl PolicyClient for StopsInCheck {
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
        self.worker.get().unwrap().stop();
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

/// A copy isn't started once the worker is told to stop, even if it was about to be.
#[tokio::test]
async fn a_stop_during_check_starts_no_copy() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    let policy = Arc::new(StopsInCheck {
        inner: h.policy.clone(),
        worker: OnceLock::new(),
    });
    let worker = Worker::new(edge.spool.clone(), policy.clone(), edge.capture.clone());
    assert!(policy.worker.set(worker.clone()).is_ok());
    worker.tick(now()).await.unwrap();
    assert!(edge.capture.captured().is_empty());

    edge.worker.tick(now() + 1).await.unwrap();
    assert_eq!(sent_to(&edge.capture.captured()), ["a@example.org"]);
}

/// The provider times out after a second and a bit.
struct SlowlyThrottled;

#[async_trait]
impl DeliveryBackend for SlowlyThrottled {
    async fn submit(&self, _: &Submission<'_>) -> Result<String, SubmitError> {
        tokio::time::sleep(Duration::from_millis(1100)).await;
        Err(SubmitError::Temporary("Timeout".into()))
    }
}

/// The backoff runs from when the copy failed, including the time the message waited behind others
/// in the same tick.
#[tokio::test]
async fn backoff_runs_from_the_failure() {
    let h = Harness::new().await;
    let edge = h
        .edge_with(h.policy.clone(), Some(Arc::new(SlowlyThrottled)))
        .await;
    for _ in 0..=DEFAULT_CONCURRENCY {
        send_ok(&edge, &h.secret, &["a@example.org"]).await;
    }
    let t = now() + 1;
    edge.worker.tick(t).await.unwrap();
    let mut next: Vec<u64> = edge
        .spool
        .all()
        .await
        .unwrap()
        .iter()
        .map(|e| e.next_attempt_unix - t - BACKOFF_BASE_SECS)
        .collect();
    next.sort();
    assert!(next[0] >= 1, "{next:?}");
    assert!(next[DEFAULT_CONCURRENCY] >= 2, "{next:?}");
}
