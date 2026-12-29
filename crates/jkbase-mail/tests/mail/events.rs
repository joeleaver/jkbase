//! SES events through the queue: signed SNS envelopes pushed into an in-memory queue, drained by
//! the real poller into the REAL server side. Each test fails if its outcome (module table in
//! `jkbase_mail::events`) is wrong: a message deleted that should wait, or kept that should go.

use crate::common;

use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use common::events::*;
use common::*;
use jkbase_mail::events::{
    CHUNK, EventQueue, HOLD_MAX, IN_HAND_SECS, PassStats, Poller, QueueMessage, RENEW_AFTER,
    RETRY_PAUSE_MAX, retry_wait,
};
use jkbase_mail::policy::PolicyClient;
use serde_json::{Value, json};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::{layer::SubscriberExt, registry};

fn stats(received: usize, deleted: usize, retried: usize, poisoned: usize) -> PassStats {
    PassStats {
        received,
        deleted,
        retried,
        poisoned,
        unmatched: 0,
        parked: 0,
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
    // While a process has a single subscriber, tracing asks only the thread that reaches a log line
    // first whether anybody wants it, and another test's says no for all. With two it asks both.
    // The second wants nothing, so that no line is settled before `sub` is there.
    static SECOND: OnceLock<tracing::Dispatch> = OnceLock::new();
    SECOND.get_or_init(|| tracing::Dispatch::new(registry().with(LevelFilter::OFF)));
    (c.clone(), tracing::subscriber::set_default(sub))
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// An applied event and SES's setup notice are done with: deleted. An event naming a provider id
/// no send has may have beaten the edge's `submitted`: held, asked about again after 30 s, then
/// 2 min, and deleted on the third such answer, changing nothing and spending one receive.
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
    assert_eq!(edge.poller.holding(), 1);
    // Not asked again before its wait.
    assert_eq!(edge.poller.pass().await.unwrap(), PassStats::default());
    elapse(&edge.events, &edge.poller, Duration::from_secs(30));
    assert_eq!(edge.poller.pass().await.unwrap(), unmatched(0, 0));
    assert!(edge.events.deleted().is_empty());
    elapse(&edge.events, &edge.poller, Duration::from_secs(119));
    assert_eq!(edge.poller.pass().await.unwrap(), PassStats::default());
    elapse(&edge.events, &edge.poller, Duration::from_secs(1));
    assert_eq!(edge.events.receives(&q), Some(1));
    assert_eq!(edge.poller.pass().await.unwrap(), unmatched(0, 1));
    assert_eq!(edge.events.deleted(), vec![q]);
    assert_eq!(edge.poller.holding(), 0);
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
    assert_eq!(edge.events.visibility(&q), Some(IN_HAND_SECS));
    // Far longer than one visibility in all: it stays hidden only because the poller renews it.
    for _ in 0..MAX_RECEIVES + 2 {
        elapse(&edge.events, &poller, RENEW_AFTER + Duration::from_secs(30));
        assert_eq!(poller.pass().await.unwrap(), stats(0, 0, 1, 0));
        assert!(edge.events.in_flight(&q));
        assert_eq!(poller.holding(), 1);
    }
    assert_eq!(edge.events.receives(&q), Some(1));
    assert!(edge.events.dead().is_empty());
    assert!(h.store.list_mail_suppressions(PROJECT).unwrap().is_empty());

    flaky.set_down(false);
    // Each failure backs that message off (`retry_wait`); once its wait is over it is applied.
    assert_eq!(poller.pass().await.unwrap(), stats(0, 0, 0, 0));
    elapse(&edge.events, &poller, RETRY_PAUSE_MAX);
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
    // The stuck one is backed off, not asked again at once; the new one is applied.
    assert_eq!(poller.pass().await.unwrap(), stats(1, 1, 0, 0));
    assert_eq!(edge.events.deleted(), vec![q_fine]);
    assert_eq!(edge.events.ids(), vec![q_stuck]);
    assert_eq!(poller.holding(), 1);
}

/// Ten or more events the server always fails on, older than everything else in hand, don't stand
/// in front of it: what keeps failing goes to the back, so another project's held event is
/// retried and applied within a round or two, not when the stuck ones' holds lapse.
#[tokio::test]
async fn stuck_events_do_not_starve_the_rest_in_hand() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let pid = edge.capture.captured()[0].provider_id.clone();
    let flaky = Flaky::new(h.policy.clone(), true, Some("p-stuck".into()));
    let poller = Poller::new(edge.events.clone(), Arc::new(verifier()), flaky.clone());
    for i in 0..2 * CHUNK {
        edge.events.push(
            String::from_utf8(sns_notification(
                &format!("n-stuck-{i}"),
                &complaint("p-stuck"),
            ))
            .unwrap(),
        );
    }
    while poller.holding() < 2 * CHUNK {
        poller.pass().await.unwrap();
    }
    let q = edge
        .events
        .push(String::from_utf8(sns_notification("n-other", &complaint(&pid))).unwrap());
    poller.pass().await.unwrap();
    assert_eq!(poller.holding(), 2 * CHUNK + 1);
    // The server is back, except for the stuck project's events.
    flaky.set_down(false);
    for _ in 0..3 {
        elapse(&edge.events, &poller, RETRY_PAUSE_MAX);
        poller.pass().await.unwrap();
    }
    assert_eq!(edge.events.deleted(), vec![q]);
    assert_eq!(h.store.list_mail_suppressions(PROJECT).unwrap().len(), 1);
    assert_eq!(poller.holding(), 2 * CHUNK);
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
    elapse(&edge.events, &poller, RETRY_PAUSE_MAX);
    let before = flaky.events();
    let st = poller.pass().await.unwrap();
    assert_eq!(st, stats(0, 0, n, 0));
    assert_eq!(flaky.events() - before, CHUNK);
    assert_eq!(poller.holding(), n);
}

/// A hold ends after [`HOLD_MAX`]: the poller lets the message's visibility run out, and the next
/// receive (which counts) holds it afresh, once, not twice.
#[tokio::test]
async fn a_hold_lapses_after_hold_max() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let flaky = Flaky::new(h.policy.clone(), true, None);
    let poller = Poller::new(edge.events.clone(), Arc::new(verifier()), flaky);
    let q = edge
        .events
        .push(String::from_utf8(sns_notification("n-long", &complaint("p-x"))).unwrap());
    assert_eq!(poller.pass().await.unwrap(), stats(1, 0, 1, 0));
    let step = RENEW_AFTER + Duration::from_secs(30);
    let mut t = Duration::ZERO;
    while t + step < HOLD_MAX {
        elapse(&edge.events, &poller, step);
        t += step;
        poller.pass().await.unwrap();
        assert!(edge.events.in_flight(&q), "lapsed at {t:?}");
    }
    elapse(&edge.events, &poller, HOLD_MAX - t);
    assert_eq!(poller.pass().await.unwrap().received, 0);
    assert_eq!(poller.holding(), 0);
    elapse(
        &edge.events,
        &poller,
        Duration::from_secs(u64::from(IN_HAND_SECS)),
    );
    assert_eq!(poller.pass().await.unwrap(), stats(1, 0, 1, 0));
    assert_eq!(edge.events.receives(&q), Some(2));
    assert_eq!(poller.holding(), 1);
}

/// A slow server that answers some of each chunk keeps a round going chunk after chunk; what is
/// in hand is renewed between chunks, so none of it comes back while held (no receive spent, no
/// second copy in hand), however long the round runs.
#[tokio::test]
async fn a_long_round_renews_between_chunks() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let flaky = Flaky::new(h.policy.clone(), true, None);
    let poller = Arc::new(Poller::new(
        edge.events.clone(),
        Arc::new(verifier()),
        flaky.clone(),
    ));
    let n = 10 * CHUNK;
    let ids: Vec<String> = (0..n)
        .map(|i| {
            edge.events.push(
                String::from_utf8(sns_notification(&format!("n-{i}"), &complaint("p-x"))).unwrap(),
            )
        })
        .collect();
    while poller.holding() < n {
        poller.pass().await.unwrap();
    }
    elapse(&edge.events, &poller, RETRY_PAUSE_MAX);
    // Every handling now takes 3 s (a chunk ~30 s), and the first of each chunk gets an answer
    // (unmatched: in hand, not a failure), so the round doesn't stop early: 10 chunks, ~300 s,
    // a whole visibility.
    let base = flaky.events();
    let (q, w, f) = (
        edge.events.clone(),
        Arc::downgrade(&poller),
        Arc::downgrade(&flaky),
    );
    *flaky.on_event.lock().unwrap() = Some(Box::new(move |k| {
        if let (Some(p), Some(f)) = (w.upgrade(), f.upgrade()) {
            elapse(&q, &p, Duration::from_secs(3));
            f.set_down((k - base) % CHUNK != 1);
            f.set_unknown((k - base) % CHUNK == 1);
        }
    }));
    let st = poller.pass().await.unwrap();
    assert!(st.retried + st.unmatched >= n, "{st:?}");
    assert!(flaky.events() - base >= n, "the round stopped early");
    for id in &ids {
        assert!(edge.events.in_flight(id), "{id} came back while held");
        assert_eq!(edge.events.receives(id), Some(1), "{id}");
    }
    assert_eq!(poller.holding(), n);
}

/// The grace for an event that beat its send counts the server's answers, not receives: an event
/// whose receives were spent elsewhere (edge restarts during an outage) still gets it, and is
/// applied once the send is recorded.
#[tokio::test]
async fn the_unmatched_grace_does_not_count_receives() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let pid = edge.capture.captured()[0].provider_id.clone();
    let q = edge
        .events
        .push(String::from_utf8(sns_notification("n-early", &complaint(&pid))).unwrap());
    // Two receives spent by edges that restarted before handling it.
    for _ in 0..2 {
        assert_eq!(edge.events.receive().await.unwrap().len(), 1);
        edge.events.expire_visibility();
    }
    let flaky = Flaky::new(h.policy.clone(), false, None);
    flaky.set_unknown(true);
    let poller = Poller::new(edge.events.clone(), Arc::new(verifier()), flaky.clone());
    assert_eq!(poller.pass().await.unwrap(), unmatched(1, 0));
    assert_eq!(edge.events.receives(&q), Some(3));
    elapse(&edge.events, &poller, Duration::from_secs(30));
    assert_eq!(poller.pass().await.unwrap(), unmatched(0, 0));
    // The send's `submitted` lands; the third ask applies it.
    flaky.set_unknown(false);
    elapse(&edge.events, &poller, Duration::from_secs(120));
    assert_eq!(poller.pass().await.unwrap(), stats(0, 1, 0, 0));
    assert_eq!(h.store.list_mail_suppressions(PROJECT).unwrap().len(), 1);
    assert_eq!(edge.events.deleted(), vec![q]);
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

/// A server that answers its health check but fails one project's events isn't asked about them
/// again every round: each failure backs the message off (`retry_wait`, doubling to
/// [`RETRY_PAUSE_MAX`]), while the rest of the queue is received as before. Without the back-off
/// the poller, which doesn't pause between rounds while our side is up, asked again at once.
#[tokio::test]
async fn a_failing_event_is_backed_off_while_the_server_answers() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let flaky = Flaky::new(h.policy.clone(), false, Some("p-stuck".into()));
    let poller = Poller::new(edge.events.clone(), Arc::new(verifier()), flaky.clone());
    edge.events
        .push(String::from_utf8(sns_notification("n-stuck", &complaint("p-stuck"))).unwrap());
    assert_eq!(poller.pass().await.unwrap(), stats(1, 0, 1, 0));
    let first = flaky.events();
    for failures in 1..=8u32 {
        let asked = first + failures as usize - 1;
        // Not before its wait: rounds in a row don't ask again.
        for _ in 0..3 {
            assert_eq!(poller.pass().await.unwrap(), stats(0, 0, 0, 0));
        }
        assert_eq!(flaky.events(), asked, "asked again within its wait");
        // Due by the doubled step (2 s after the first failure, …, 60 s), and not a fixed wait.
        let step = Duration::from_secs(1 << failures.min(6)).min(RETRY_PAUSE_MAX);
        assert!(retry_wait(failures) <= step);
        elapse(&edge.events, &poller, step);
        assert_eq!(poller.pass().await.unwrap(), stats(0, 0, 1, 0));
        assert_eq!(flaky.events(), asked + 1);
    }
    assert_eq!(poller.holding(), 1);
}

#[test]
fn retry_wait_doubles_to_the_cap() {
    let s = Duration::from_secs;
    assert!(retry_wait(1) >= s(1) && retry_wait(1) <= s(2));
    assert!(retry_wait(3) >= s(4) && retry_wait(3) <= s(8));
    for f in [6, 9, u32::MAX] {
        assert!(retry_wait(f) >= RETRY_PAUSE_MAX / 2 && retry_wait(f) <= RETRY_PAUSE_MAX);
    }
}

/// The server remembers an applied notification longer than the edge accepts one, so a replay the
/// edge still takes is a duplicate; and the window covers both queues' retention back to back (a
/// redrive on the dead-letter queue's last day, then the events queue's whole retention).
#[test]
fn the_replay_memory_outlasts_the_freshness_window() {
    use jkbase_control::store::SNS_SEEN_RETENTION_SECS;
    use jkbase_mail::sns::{DEAD_LETTER_RETENTION_SECS, EVENTS_QUEUE_RETENTION_SECS, MAX_AGE_SECS};
    const {
        assert!(EVENTS_QUEUE_RETENTION_SECS == 14 * 86_400, "SQS's longest");
        assert!(MAX_AGE_SECS >= DEAD_LETTER_RETENTION_SECS + EVENTS_QUEUE_RETENTION_SECS);
        assert!(SNS_SEEN_RETENTION_SECS as i64 > MAX_AGE_SECS + jkbase_mail::sns::MAX_SKEW_SECS);
    }
}
