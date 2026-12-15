//! The loop that drains the event queue: retry what is in hand, receive a batch, [`handle`] it,
//! act on each outcome. What fails for our own reasons, and what the server matched to no send
//! yet, is *held* rather than handed back (the module doc of [`super`] says why receives are what
//! must be saved).
//!
//! It never spins. An empty receive already waited 20 s (long poll); a failed receive, or a round
//! that leaves failed messages in hand, pauses before the next, doubling from 1 s to
//! [`RETRY_PAUSE_MAX`] with jitter, so a server or SQS outage costs a call a minute (and a
//! batched visibility renewal per ten messages in hand every [`RENEW_AFTER`]). Stopping is quick:
//! the stop signal cuts a long poll or a pause short and is checked between chunks, and whatever
//! was in hand comes back after its visibility.
//!
//! **A held message never reappears while held.** Visibility is renewed before every chunk, after
//! every receive and at the end of every round, so the longest gap between two renewals is one
//! step (a chunk, a receive or a pause, each with its own deadline) and the const assert below
//! keeps that inside [`IN_HAND_SECS`]. Retrying the held also stops at the first all-failed
//! chunk or after [`RETRY_ROUND_MAX`], so a slow server can't stretch a round.
//!
//! Holding never blocks the queue: new batches are still received while up to [`HELD_MAX`] are in
//! hand, so one event the server keeps failing on (a per-event 5xx) doesn't stall every other
//! project's bounces. It rides its five receives, held up to [`HOLD_MAX`] each, into the
//! dead-letter queue.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::{EventQueue, IN_HAND_SECS, Outcome, QueueMessage, handle, sns_message_id};
use crate::policy::PolicyClient;
use crate::sns::SnsVerifier;

/// Longest pause between rounds after failures.
pub const RETRY_PAUSE_MAX: Duration = Duration::from_secs(60);
/// Longest one message's handling may take: a signing-cert fetch (10 s) then the server's answer
/// (10 s), with room. Past it the message is ours to retry (a hung server, not the message).
pub const HANDLE_TIMEOUT: Duration = Duration::from_secs(25);
/// Longest a receive may take: SQS's 20 s long poll, with room.
pub const RECEIVE_MAX: Duration = Duration::from_secs(40);
/// Longest a delete or visibility change may take. Past it the message comes back when its
/// visibility ends, which is never sooner than a renewal would have been due.
pub const MUTATE_MAX: Duration = Duration::from_secs(10);
/// Longest a round spends retrying what is in hand before it receives again.
pub const RETRY_ROUND_MAX: Duration = Duration::from_secs(60);
/// How long one receive is held. SQS keeps a receive in flight at most 12 h; holding past this
/// lets it lapse, so the next receive (which counts) takes it up again.
pub const HOLD_MAX: Duration = Duration::from_secs(11 * 3600);
/// Most messages in hand. At this many, nothing new is received until some are done: SQS allows
/// 120 000 in flight, and an SNS envelope is at most 256 KiB, so this is at most ~250 MiB.
pub const HELD_MAX: usize = 1000;
/// A held message's visibility is renewed once this old.
pub const RENEW_AFTER: Duration = Duration::from_secs(120);
/// Messages handled at once, and renewed per call (SQS's batch limit).
pub const CHUNK: usize = 10;
/// Renewal calls in flight at once.
const RENEW_CONCURRENCY: usize = 10;

/// A failed renewal is asked again this much later, not before every chunk.
const RENEW_RETRY: Duration = Duration::from_secs(15);

// A message renewed at t is due at t + RENEW_AFTER and renewed at the next renewal point, at
// most one step later (a pause, a receive, or a chunk's handling plus its deletes), the renewal
// pass itself taking up to RENEW_PASS_MAX (everything in hand, ten to a call, RENEW_CONCURRENCY
// calls at once, each at most MUTATE_MAX). So with SQS answering it never comes back while held.
// And a hold's last renewal stays inside SQS's 12 h.
const RENEW_PASS_MAX: u64 =
    (HELD_MAX + CHUNK).div_ceil(CHUNK * RENEW_CONCURRENCY) as u64 * MUTATE_MAX.as_secs();
const STEP_MAX: u64 = {
    let chunk = HANDLE_TIMEOUT.as_secs() + MUTATE_MAX.as_secs();
    let a = if RETRY_PAUSE_MAX.as_secs() > RECEIVE_MAX.as_secs() {
        RETRY_PAUSE_MAX.as_secs()
    } else {
        RECEIVE_MAX.as_secs()
    };
    if a > chunk { a } else { chunk }
};
const _: () = assert!(
    RENEW_AFTER.as_secs() + STEP_MAX + RENEW_PASS_MAX < IN_HAND_SECS as u64
        && HOLD_MAX.as_secs() + IN_HAND_SECS as u64 <= 12 * 3600
);

/// How long to wait before asking again about an event the server matched to no send, after its
/// `answers`th such answer: it may have beaten the edge's `submitted` report, which the worker
/// retries every 30 s. 30 s, then 2 min; `None` from the third answer on, when it is deleted (a
/// deleted project's events are unmatched forever, and must not pile up in the dead-letter
/// queue). Counted in hand, not by receives, so a receive spent elsewhere (an edge restart, a
/// lapsed hold) never shortens the grace.
pub fn unmatched_wait(answers: u32) -> Option<Duration> {
    match answers {
        0 | 1 => Some(Duration::from_secs(30)),
        2 => Some(Duration::from_secs(120)),
        _ => None,
    }
}

/// The pause after `failures` failed rounds in a row: half of the doubled step plus a random half.
fn pause(failures: u32) -> Duration {
    let step = Duration::from_secs(1u64 << failures.clamp(1, 6)).min(RETRY_PAUSE_MAX);
    let mut b = [0u8; 2];
    let r = getrandom::getrandom(&mut b).map_or(0, |()| u16::from_le_bytes(b));
    step / 2 + step.mul_f64(f64::from(r) / f64::from(u16::MAX) / 2.0)
}

/// What one round did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PassStats {
    /// Newly received this round.
    pub received: usize,
    pub deleted: usize,
    /// Failed for our own reasons this round, or not tried: in hand.
    pub retried: usize,
    /// Matched no send: in hand for a later try, or deleted at the last.
    pub unmatched: usize,
    pub poisoned: usize,
}

impl PassStats {
    fn add(&mut self, o: PassStats) {
        self.received += o.received;
        self.deleted += o.deleted;
        self.retried += o.retried;
        self.unmatched += o.unmatched;
        self.poisoned += o.poisoned;
    }
}

/// A message in hand.
struct Held {
    msg: QueueMessage,
    /// When this receive was taken: the hold ends [`HOLD_MAX`] after.
    since: Instant,
    /// When its visibility was last set.
    hidden: Instant,
    /// Not tried again before this.
    not_before: Instant,
    /// How many times the server matched it to no send.
    unmatched: u32,
}

/// How a round ended.
enum Round {
    Done { st: PassStats, polled: bool },
    ReceiveFailed(anyhow::Error),
    Stopped,
}

pub struct Poller {
    queue: Arc<dyn EventQueue>,
    verifier: Arc<SnsVerifier>,
    policy: Arc<dyn PolicyClient>,
    /// Everything in hand, by queue id: what failed for our own reasons and what waits for a
    /// later try, and, during a round, what is about to be handled.
    held: Mutex<HashMap<String, Held>>,
    /// The clock (tests pin it).
    now: fn() -> u64,
}

impl Poller {
    pub fn new(
        queue: Arc<dyn EventQueue>,
        verifier: Arc<SnsVerifier>,
        policy: Arc<dyn PolicyClient>,
    ) -> Self {
        Self {
            queue,
            verifier,
            policy,
            held: Mutex::new(HashMap::new()),
            now: crate::now_unix,
        }
    }

    /// Messages in hand now.
    pub fn holding(&self) -> usize {
        self.held.lock().unwrap().len()
    }

    /// Tests: what is in hand behaves as if `d` had passed (its holds, renewals and waits age).
    #[doc(hidden)]
    pub fn age_held(&self, d: Duration) {
        for h in self.held.lock().unwrap().values_mut() {
            h.since -= d;
            h.hidden -= d;
            h.not_before -= d;
        }
    }

    /// One round, as [`Self::run`] does it: retry what is due in hand, then (below [`HELD_MAX`])
    /// receive and handle a batch.
    pub async fn pass(&self) -> anyhow::Result<PassStats> {
        let (_tx, mut stop) = watch::channel(false);
        match self.round(&mut stop).await {
            Round::Done { st, .. } => Ok(st),
            Round::ReceiveFailed(e) => Err(e),
            Round::Stopped => unreachable!("nothing stops a pass"),
        }
    }

    async fn round(&self, stop: &mut watch::Receiver<bool>) -> Round {
        let mut st = self.retry_held(stop).await;
        if *stop.borrow() {
            return Round::Stopped;
        }
        let mut polled = false;
        if self.holding() < HELD_MAX {
            polled = true;
            // The last chunk was a step; the receive is another.
            self.renew_due().await;
            let got = tokio::select! {
                r = tokio::time::timeout(RECEIVE_MAX, self.queue.receive()) => {
                    r.unwrap_or_else(|_| Err(anyhow::anyhow!("SQS receive: no answer in time")))
                }
                _ = stop.wait_for(|s| *s) => return Round::Stopped,
            };
            match got {
                Ok(msgs) => {
                    st.received += msgs.len();
                    let ids = self.take_in(msgs);
                    st.add(self.work(&ids, None, None).await);
                }
                Err(e) => {
                    self.renew_due().await;
                    return Round::ReceiveFailed(e);
                }
            }
        }
        self.renew_due().await;
        Round::Done { st, polled }
    }

    /// Put a received batch in hand, due now. A message already in hand (its visibility lapsed
    /// and it came back) keeps its count of unmatched answers but takes the new receipt.
    fn take_in(&self, msgs: Vec<QueueMessage>) -> Vec<String> {
        let at = Instant::now();
        let mut held = self.held.lock().unwrap();
        msgs.into_iter()
            .map(|msg| {
                let id = msg.id.clone();
                let unmatched = held.get(&id).map_or(0, |h| h.unmatched);
                held.insert(
                    id.clone(),
                    Held {
                        msg,
                        since: at,
                        hidden: at,
                        not_before: at,
                        unmatched,
                    },
                );
                id
            })
            .collect()
    }

    /// Retry what in hand is due, least recently tried first, a chunk at a time, stopping at the
    /// first chunk in which every one failed again (our side is still down), after
    /// [`RETRY_ROUND_MAX`], or on `stop`. A retry sets `not_before` to when it failed, so what
    /// keeps failing goes to the back: ten events the server always fails on can't stand in
    /// front of everyone else's.
    async fn retry_held(&self, stop: &watch::Receiver<bool>) -> PassStats {
        let now = Instant::now();
        let mut due: Vec<(Instant, String)> = {
            let held = self.held.lock().unwrap();
            held.iter()
                .filter(|(_, h)| h.not_before <= now)
                .map(|(id, h)| (h.not_before, id.clone()))
                .collect()
        };
        due.sort();
        let ids: Vec<String> = due.into_iter().map(|(_, id)| id).collect();
        // Renew first even with nothing due: the pause before this round was a step.
        self.renew_due().await;
        self.work(&ids, Some(now + RETRY_ROUND_MAX), Some(stop))
            .await
    }

    /// Handle the messages in hand named by `ids`, [`CHUNK`] at a time, renewing what is due
    /// before each chunk. With a `deadline` (retrying the held), it stops at the first chunk
    /// that all failed or once past the deadline; what it didn't try stays in hand and counts as
    /// retried.
    async fn work(
        &self,
        ids: &[String],
        deadline: Option<Instant>,
        stop: Option<&watch::Receiver<bool>>,
    ) -> PassStats {
        let mut st = PassStats::default();
        let mut tried = 0;
        for chunk in ids.chunks(CHUNK) {
            if stop.is_some_and(|s| *s.borrow()) || deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
            self.renew_due().await;
            let batch: Vec<Held> = {
                let mut held = self.held.lock().unwrap();
                chunk.iter().filter_map(|id| held.remove(id)).collect()
            };
            tried += chunk.len();
            let n = batch.len();
            let s = self.process(batch).await;
            st.add(s);
            if deadline.is_some() && n > 0 && s.retried == n {
                break;
            }
        }
        st.retried += ids.len() - tried;
        st
    }

    /// Handle `batch` at once, then act on each outcome; what stays in hand goes back.
    async fn process(&self, batch: Vec<Held>) -> PassStats {
        let now = (self.now)();
        let outcomes = futures_util::future::join_all(batch.iter().map(|h| {
            let work = handle(&self.verifier, &*self.policy, h.msg.body.as_bytes(), now);
            async move {
                tokio::time::timeout(HANDLE_TIMEOUT, work)
                    .await
                    .unwrap_or_else(|_| Outcome::Retry("no answer in time".into()))
            }
        }))
        .await;
        let mut st = PassStats::default();
        let mut keep = Vec::new();
        let mut deletes = Vec::new();
        for (mut h, outcome) in batch.into_iter().zip(outcomes) {
            let m = &h.msg;
            match outcome {
                Outcome::Done => {
                    st.deleted += 1;
                    deletes.push(h.msg);
                }
                Outcome::Unmatched => {
                    st.unmatched += 1;
                    h.unmatched += 1;
                    match unmatched_wait(h.unmatched) {
                        Some(wait) => {
                            h.not_before = Instant::now() + wait;
                            keep.push(h);
                        }
                        None => {
                            tracing::warn!(
                                sns_message_id = %sns_message_id(m.body.as_bytes()),
                                sqs_id = %m.id,
                                receives = m.receive_count,
                                "SES event matches no send; dropped"
                            );
                            st.deleted += 1;
                            deletes.push(h.msg);
                        }
                    }
                }
                Outcome::Retry(why) => {
                    st.retried += 1;
                    tracing::warn!(sqs_id = %m.id, receives = m.receive_count, error = %why, "SES event deferred; held");
                    h.not_before = Instant::now();
                    keep.push(h);
                }
                Outcome::Poison(why) => {
                    st.poisoned += 1;
                    tracing::error!(
                        sns_message_id = %sns_message_id(m.body.as_bytes()),
                        sqs_id = %m.id,
                        receives = m.receive_count,
                        error = %why,
                        "SES event refused; left for the dead-letter queue"
                    );
                }
            }
        }
        {
            let mut held = self.held.lock().unwrap();
            for h in keep {
                held.insert(h.msg.id.clone(), h);
            }
        }
        futures_util::future::join_all(deletes.iter().map(|m| self.delete(m))).await;
        st
    }

    /// Let holds past [`HOLD_MAX`] lapse back to the queue, and renew the visibility of the rest
    /// that are due, ten to a call.
    async fn renew_due(&self) {
        let due: Vec<(String, String)> = {
            let mut held = self.held.lock().unwrap();
            held.retain(|_, h| {
                let lapse = h.since.elapsed() >= HOLD_MAX;
                if lapse {
                    // Its visibility runs out within IN_HAND_SECS; the next receive holds it.
                    tracing::warn!(sqs_id = %h.msg.id, receives = h.msg.receive_count, "SES event still failing; back to the queue");
                }
                !lapse
            });
            let mut due: Vec<_> = held
                .values()
                .filter(|h| h.hidden.elapsed() >= RENEW_AFTER)
                .map(|h| (h.hidden, h.msg.id.clone(), h.msg.receipt.clone()))
                .collect();
            due.sort();
            due.into_iter().map(|(_, id, r)| (id, r)).collect()
        };
        if due.is_empty() {
            return;
        }
        let batches: Vec<&[(String, String)]> = due.chunks(CHUNK).collect();
        let mut renewed = Vec::with_capacity(batches.len());
        for group in batches.chunks(RENEW_CONCURRENCY) {
            renewed
                .extend(futures_util::future::join_all(group.iter().map(|c| self.renew(c))).await);
        }
        let mut held = self.held.lock().unwrap();
        for (at, ok, failed) in renewed {
            for id in ok {
                if let Some(h) = held.get_mut(&id) {
                    h.hidden = at;
                }
            }
            // Due again in RENEW_RETRY; its last visibility still has most of IN_HAND_SECS.
            let retry_at = at.checked_sub(RENEW_AFTER - RENEW_RETRY).unwrap_or(at);
            for id in failed {
                if let Some(h) = held.get_mut(&id) {
                    h.hidden = h.hidden.max(retry_at);
                }
            }
        }
    }

    /// Renew up to ten messages' visibility in one call: when it was asked, which it renewed and
    /// which it didn't.
    async fn renew(&self, c: &[(String, String)]) -> (Instant, Vec<String>, Vec<String>) {
        let receipts: Vec<&str> = c.iter().map(|(_, r)| r.as_str()).collect();
        let at = Instant::now();
        let ok = match tokio::time::timeout(
            MUTATE_MAX,
            self.queue.change_visibility_batch(&receipts, IN_HAND_SECS),
        )
        .await
        {
            Ok(Ok(ok)) => ok,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, n = c.len(), "SES event visibility not renewed");
                Vec::new()
            }
            Err(_) => {
                tracing::warn!(
                    n = c.len(),
                    "SES event visibility renewal: no answer in time"
                );
                Vec::new()
            }
        };
        let (mut done, mut failed) = (Vec::new(), Vec::new());
        for (i, (id, _)) in c.iter().enumerate() {
            if ok.get(i).copied().unwrap_or(false) {
                done.push(id.clone());
            } else {
                failed.push(id.clone());
            }
        }
        (at, done, failed)
    }

    async fn delete(&self, m: &QueueMessage) {
        let r = tokio::time::timeout(MUTATE_MAX, self.queue.delete(&m.receipt)).await;
        if let Some(e) = match r {
            Ok(r) => r.err(),
            Err(_) => Some(anyhow::anyhow!("no answer in time")),
        } {
            // It comes back and is reported again; the server answers `duplicate`.
            tracing::warn!(sqs_id = %m.id, error = %e, "SES event not deleted");
        }
    }

    /// Drain the queue until `stop` turns true (or its sender is dropped).
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        let mut failures = 0u32;
        loop {
            if *stop.borrow() {
                break;
            }
            match self.round(&mut stop).await {
                Round::Stopped => break,
                Round::Done { st, polled } if st.retried == 0 && polled => {
                    failures = 0;
                    continue;
                }
                Round::Done { .. } => {}
                Round::ReceiveFailed(e) => {
                    tracing::error!(error = %e, failures = failures + 1, "SES event queue receive failed");
                }
            }
            failures = failures.saturating_add(1);
            tokio::select! {
                _ = tokio::time::sleep(pause(failures)) => {}
                _ = stop.wait_for(|s| *s) => break,
            }
        }
        tracing::info!(held = self.holding(), "SES event poller stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmatched_is_retried_twice_then_dropped() {
        let v: Vec<_> = (1..=4).map(unmatched_wait).collect();
        let s = Duration::from_secs;
        assert_eq!(v, [Some(s(30)), Some(s(120)), None, None]);
    }

    #[test]
    fn pause_doubles_with_jitter_and_caps() {
        for f in [1, 2, 5, 6, 7, 40, u32::MAX] {
            let step = Duration::from_secs(1 << f.clamp(1, 6)).min(RETRY_PAUSE_MAX);
            for _ in 0..20 {
                let p = pause(f);
                assert!(p >= step / 2 && p <= step, "{f}: {p:?}");
            }
        }
    }
}
