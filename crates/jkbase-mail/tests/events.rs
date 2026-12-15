//! SES events through the queue: signed SNS envelopes pushed into an in-memory queue, drained by
//! the real poller into the REAL server side. Each test fails if its outcome (module table in
//! `jkbase_mail::events`) is wrong: a message deleted that should wait, or kept that should go.

mod common;

use std::io::Write;
use std::sync::{Arc, Mutex};

use common::*;
use jkbase_common::mail_edge::*;
use jkbase_mail::events::{CHUNK, EventQueue, IN_HAND_SECS, PassStats, Poller, QueueMessage};
use jkbase_mail::policy::{PolicyClient, PolicyError};
use serde_json::{Value, json};

fn complaint(pid: &str) -> Value {
    json!({"eventType": "Complaint", "mail": {"messageId": pid, "timestamp": "2026-12-15T10:00:00.000Z"},
    "complaint": {"complainedRecipients": [{"emailAddress": "a@example.org"}],
                  "timestamp": "2026-12-15T10:00:00.000Z"}})
}

fn stats(received: usize, deleted: usize, retried: usize, poisoned: usize) -> PassStats {
    PassStats {
        received,
        deleted,
        retried,
        poisoned,
        unmatched: 0,
    }
}

fn unmatched(received: usize, deleted: usize) -> PassStats {
    PassStats {
        received,
        deleted,
        unmatched: 1,
        ..PassStats::default()
    }
}

/// The real server, but `event` fails retryably while `down`, or always for one provider id:
/// our side failing, not the message.
struct Flaky {
    inner: Arc<dyn PolicyClient>,
    down: std::sync::atomic::AtomicBool,
    fails_for: Option<String>,
    events: std::sync::atomic::AtomicUsize,
}

impl Flaky {
    fn new(inner: Arc<dyn PolicyClient>, down: bool, fails_for: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            down: down.into(),
            fails_for,
            events: 0.into(),
        })
    }
    fn set_down(&self, d: bool) {
        self.down.store(d, std::sync::atomic::Ordering::SeqCst);
    }
    fn events(&self) -> usize {
        self.events.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl PolicyClient for Flaky {
    async fn key(&self, k: &str) -> Result<KeyResponse, PolicyError> {
        self.inner.key(k).await
    }
    async fn authorize(&self, r: &AuthorizeRequest) -> Result<AuthorizeResponse, PolicyError> {
        self.inner.authorize(r).await
    }
    async fn release(&self, id: &str) -> Result<(), PolicyError> {
        self.inner.release(id).await
    }
    async fn check(&self, id: &str) -> Result<CheckResponse, PolicyError> {
        self.inner.check(id).await
    }
    async fn submitted(&self, id: &str, pid: &str) -> Result<(), PolicyError> {
        self.inner.submitted(id, pid).await
    }
    async fn failed(&self, id: &str, why: &str) -> Result<(), PolicyError> {
        self.inner.failed(id, why).await
    }
    async fn event(&self, ev: &ProviderEvent) -> Result<EventOutcome, PolicyError> {
        self.events.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.down.load(std::sync::atomic::Ordering::SeqCst)
            || self.fails_for.as_deref() == Some(ev.provider_message_id.as_str())
        {
            return Err(PolicyError::Retryable("HTTP 503".into()));
        }
        self.inner.event(ev).await
    }
}

/// The log lines written while `f` runs (the test runtime is single-threaded, so a thread-local
/// subscriber sees the poller's events).
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_logs() -> (Captured, tracing::subscriber::DefaultGuard) {
    let c = Captured::default();
    let w = c.clone();
    let sub = tracing_subscriber::fmt()
        .with_writer(move || w.clone())
        .with_ansi(false)
        .finish();
    (c.clone(), tracing::subscriber::set_default(sub))
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// An applied event and SES's setup notice are done with: deleted. An event naming a provider id
/// no send has may have beaten the edge's `submitted`: hidden 30 s, then 2 min, and deleted on
/// its third receive, changing nothing.
#[tokio::test]
async fn applied_setup_and_unknown_events_are_deleted() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let id = send_ok(&edge, &h.secret, &["a@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let pid = edge.capture.captured()[0].provider_id.clone();
    let before = format!("{:?}", send_record(&h.store, &id));

    let (q, st) = edge
        .deliver_event(sns_notification(
            "n-foreign",
            &complaint("never-issued-0001"),
        ))
        .await;
    assert_eq!(st, unmatched(1, 0));
    assert_eq!(edge.events.visibility(&q), Some(30));
    edge.events.expire_visibility();
    assert_eq!(edge.poller.pass().await.unwrap(), unmatched(1, 0));
    assert_eq!(edge.events.visibility(&q), Some(120));
    assert!(edge.events.deleted().is_empty());
    edge.events.expire_visibility();
    assert_eq!(edge.poller.pass().await.unwrap(), unmatched(1, 1));
    assert_eq!(edge.events.deleted(), vec![q]);
    assert!(edge.events.dead().is_empty());
    assert_eq!(format!("{:?}", send_record(&h.store, &id)), before);
    assert!(h.store.list_mail_suppressions(PROJECT).unwrap().is_empty());
    send_ok(&edge, &h.secret, &["a@example.org"]).await;

    let notice = jkbase_mail::sns::SES_TOPIC_VALIDATED;
    let (_, st) = edge
        .deliver_event(sns_notification_raw("n-setup", notice))
        .await;
    assert_eq!(st, stats(1, 1, 0, 0));

    let (_, st) = edge
        .deliver_event(sns_notification("n-real", &complaint(&pid)))
        .await;
    assert_eq!(st, stats(1, 1, 0, 0));
    assert_eq!(h.store.list_mail_suppressions(PROJECT).unwrap().len(), 1);
    assert!(edge.events.ids().is_empty());

    // The same notification again (SQS delivers at least once) is a duplicate: also deleted.
    let (_, st) = edge
        .deliver_event(sns_notification("n-real", &complaint(&pid)))
        .await;
    assert_eq!(st, stats(1, 1, 0, 0));
}

/// Forged, foreign and unreadable messages are never applied and never deleted: each is logged as
/// an error with its SNS `MessageId`, comes back, and after `maxReceiveCount` receives lands in
/// the dead-letter queue.
#[tokio::test]
async fn poison_is_logged_and_left_for_the_dead_letter_queue() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let pid = edge.capture.captured()[0].provider_id.clone();

    // Signed by a key that isn't SNS's: the signature of a real-looking complaint is broken.
    let mut forged: Value =
        serde_json::from_slice(&sns_notification("n-forged", &complaint(&pid))).unwrap();
    forged["Message"] = json!(
        complaint(&pid)
            .to_string()
            .replace("Complaint", "Complaint ")
    );
    let mut foreign: Value =
        serde_json::from_slice(&sns_notification("n-foreign-topic", &complaint(&pid))).unwrap();
    foreign["TopicArn"] = json!("arn:aws:sns:ca-central-1:999999999999:attacker");
    let poison = [
        serde_json::to_vec(&forged).unwrap(),
        serde_json::to_vec(&foreign).unwrap(),
        // Verified, but not an event: SES's notice reworded, a changed format.
        sns_notification_raw(
            "n-odd-0",
            "Successfully validated SNS topic for Amazon SES event publishing",
        ),
        sns_notification_raw("n-odd-1", r#"{"eventKind":"Bounce"}"#),
        b"not json".to_vec(),
    ];
    for p in &poison {
        edge.events.push(String::from_utf8(p.clone()).unwrap());
    }

    let (logs, guard) = capture_logs();
    let st = edge.poller.pass().await.unwrap();
    drop(guard);
    assert_eq!(st, stats(5, 0, 0, 5));
    let logs = logs.text();
    for id in ["n-forged", "n-foreign-topic", "n-odd-0", "n-odd-1"] {
        assert!(
            logs.lines()
                .any(|l| l.contains("ERROR") && l.contains(&format!("sns_message_id={id}"))),
            "{id} not logged:\n{logs}"
        );
    }
    assert!(logs.contains("sns_message_id=?"), "{logs}");
    // Nothing was applied: the complaint never suppressed anyone.
    assert!(h.store.list_mail_suppressions(PROJECT).unwrap().is_empty());

    for _ in 1..MAX_RECEIVES {
        edge.events.expire_visibility();
        assert_eq!(edge.poller.pass().await.unwrap(), stats(5, 0, 0, 5));
    }
    edge.events.expire_visibility();
    assert_eq!(edge.poller.pass().await.unwrap(), stats(0, 0, 0, 0));
    assert_eq!(edge.events.dead().len(), 5);
    assert!(edge.events.deleted().is_empty());
    assert!(h.store.list_mail_suppressions(PROJECT).unwrap().is_empty());
}

/// The server failing is our fault, not the message's: the poller holds it, hidden for
/// [`IN_HAND_SECS`], and retries it every round without receiving it again (receives are what
/// send a message to the dead-letter queue). Once the server is back it is applied.
#[tokio::test]
async fn transient_failure_holds_without_spending_receives() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let pid = edge.capture.captured()[0].provider_id.clone();

    let flaky = Flaky::new(h.policy.clone(), true, None);
    let poller = Poller::new(edge.events.clone(), Arc::new(verifier()), flaky.clone());
    let q = edge
        .events
        .push(String::from_utf8(sns_notification("n-later", &complaint(&pid))).unwrap());
    assert_eq!(poller.pass().await.unwrap(), stats(1, 0, 1, 0));
    for _ in 0..MAX_RECEIVES + 2 {
        assert_eq!(edge.events.visibility(&q), Some(IN_HAND_SECS));
        assert_eq!(poller.holding(), 1);
        assert_eq!(poller.pass().await.unwrap(), stats(0, 0, 1, 0));
    }
    assert_eq!(edge.events.receives(&q), Some(1));
    assert!(edge.events.dead().is_empty());
    assert!(h.store.list_mail_suppressions(PROJECT).unwrap().is_empty());

    flaky.set_down(false);
    assert_eq!(poller.pass().await.unwrap(), stats(0, 1, 0, 0));
    assert_eq!(poller.holding(), 0);
    assert_eq!(edge.events.deleted(), vec![q]);
    assert_eq!(h.store.list_mail_suppressions(PROJECT).unwrap().len(), 1);
}

/// One event the server keeps failing on doesn't hold up the rest: new batches are still received
/// and applied while it is in hand.
#[tokio::test]
async fn a_held_event_does_not_block_the_queue() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    send_ok(&edge, &h.secret, &["b@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let cap = edge.capture.captured();
    let (stuck, fine) = (cap[0].provider_id.clone(), cap[1].provider_id.clone());

    let flaky = Flaky::new(h.policy.clone(), false, Some(stuck.clone()));
    let poller = Poller::new(edge.events.clone(), Arc::new(verifier()), flaky);
    let q_stuck = edge
        .events
        .push(String::from_utf8(sns_notification("n-stuck", &complaint(&stuck))).unwrap());
    assert_eq!(poller.pass().await.unwrap(), stats(1, 0, 1, 0));
    let q_fine = edge
        .events
        .push(String::from_utf8(sns_notification("n-fine", &complaint(&fine))).unwrap());
    assert_eq!(poller.pass().await.unwrap(), stats(1, 1, 1, 0));
    assert_eq!(edge.events.deleted(), vec![q_fine]);
    assert_eq!(edge.events.ids(), vec![q_stuck]);
    assert_eq!(poller.holding(), 1);
}

/// With the server down, a round stops retrying at its first all-failed chunk: a hung server
/// costs one handling timeout a round, not one per message in hand. All stay held.
#[tokio::test]
async fn a_down_server_is_probed_one_chunk_a_round() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let flaky = Flaky::new(h.policy.clone(), true, None);
    let poller = Poller::new(edge.events.clone(), Arc::new(verifier()), flaky.clone());
    let n = 3 * CHUNK;
    for i in 0..n {
        edge.events.push(
            String::from_utf8(sns_notification(&format!("n-{i}"), &complaint("p-unknown")))
                .unwrap(),
        );
    }
    // Received in batches of 10: each round retries one held chunk, then takes a new batch.
    let mut received = 0;
    while received < n {
        received += poller.pass().await.unwrap().received;
    }
    assert_eq!(poller.holding(), n);
    let before = flaky.events();
    let st = poller.pass().await.unwrap();
    assert_eq!(st, stats(0, 0, n, 0));
    assert_eq!(flaky.events() - before, CHUNK);
    assert_eq!(poller.holding(), n);
}

/// A stopped poller returns promptly, even mid long-poll, and handles nothing after the stop.
#[tokio::test(start_paused = true)]
async fn poller_stops_cleanly() {
    struct Never;
    #[async_trait::async_trait]
    impl EventQueue for Never {
        async fn receive(&self) -> anyhow::Result<Vec<QueueMessage>> {
            std::future::pending().await
        }
        async fn delete(&self, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn change_visibility(&self, _: &str, _: u32) -> anyhow::Result<()> {
            unreachable!()
        }
    }
    let h = Harness::new().await;
    let policy: Arc<dyn PolicyClient> = h.policy.clone();
    let p = Poller::new(Arc::new(Never), Arc::new(verifier()), policy.clone());
    let (tx, rx) = tokio::sync::watch::channel(false);
    let run = tokio::spawn(p.run(rx));
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    tx.send(true).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), run)
        .await
        .expect("poller didn't stop")
        .unwrap();

    // A failing queue backs off rather than spinning, and still stops.
    struct Broken(Mutex<u32>);
    #[async_trait::async_trait]
    impl EventQueue for Broken {
        async fn receive(&self) -> anyhow::Result<Vec<QueueMessage>> {
            *self.0.lock().unwrap() += 1;
            anyhow::bail!("SQS down")
        }
        async fn delete(&self, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn change_visibility(&self, _: &str, _: u32) -> anyhow::Result<()> {
            unreachable!()
        }
    }
    let q = Arc::new(Broken(Mutex::new(0)));
    let p = Poller::new(q.clone(), Arc::new(verifier()), policy);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let run = tokio::spawn(p.run(rx));
    tokio::time::sleep(std::time::Duration::from_secs(600)).await;
    // Pauses of 2, 4, 8, 16, 32 s, then 60 s, each jittered down by up to half: 15 to 25 calls
    // in ten minutes, not thousands.
    let calls = *q.0.lock().unwrap();
    assert!((14..=26).contains(&calls), "{calls} receives");
    tx.send(true).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), run)
        .await
        .expect("poller didn't stop")
        .unwrap();
}
