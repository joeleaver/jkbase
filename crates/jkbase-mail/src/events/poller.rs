//! The loop that drains the event queue: retry what is in hand, receive a batch, [`handle`] it,
//! act on each outcome. While our side fails, what failed is *held* rather than handed back (the
//! module doc of [`super`] says why receives are what must be saved).
//!
//! It never spins. An empty receive already waited 20 s (long poll); a failed receive, or a round
//! that leaves messages in hand, pauses before the next, doubling from 1 s to
//! [`RETRY_PAUSE_MAX`] with jitter, so a server or SQS outage costs a call a minute (and a
//! visibility renewal per message in hand every [`RENEW_AFTER`]). Stopping is clean: the stop
//! signal cuts a long poll or a pause short, never a handling round, and whatever was in hand
//! comes back after its visibility.
//!
//! Holding never blocks the queue: new batches are still received while up to [`HELD_MAX`] are in
//! hand, so one event the server keeps failing on (a per-event 5xx) doesn't stall every other
//! project's bounces. It rides its five receives, held up to [`HOLD_MAX`] each, into the
//! dead-letter queue. When the server is down outright, retrying stops at the first all-failed
//! chunk of a round ([`CHUNK`]), so a hung server costs one [`HANDLE_TIMEOUT`] per round, not one
//! per message in hand.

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
/// How long one receive is held. SQS keeps a receive in flight at most 12 h; holding past this
/// lets it lapse, so the next receive (which counts) takes it up again.
pub const HOLD_MAX: Duration = Duration::from_secs(11 * 3600);
/// Most messages in hand. At this many, nothing new is received until some are done: SQS allows
/// 120 000 in flight, and each held message costs a renewal every [`RENEW_AFTER`].
pub const HELD_MAX: usize = 1000;
/// A held message's visibility is renewed once this old.
pub const RENEW_AFTER: Duration = Duration::from_secs(120);
/// Messages handled at once.
pub const CHUNK: usize = 10;
/// SQS's long poll: the longest a receive waits.
const LONG_POLL: Duration = Duration::from_secs(20);

// Between two renewals of a held message fit: a round's held chunk and new chunk (each at most
// one HANDLE_TIMEOUT, since a held round stops at its first all-failed chunk), a long poll, and
// a pause. So it never comes back while held. And a hold's last renewal stays inside SQS's 12 h.
const _: () = assert!(
    RENEW_AFTER.as_secs()
        + 2 * HANDLE_TIMEOUT.as_secs()
        + LONG_POLL.as_secs()
        + RETRY_PAUSE_MAX.as_secs()
        < IN_HAND_SECS as u64
        && HOLD_MAX.as_secs() + IN_HAND_SECS as u64 <= 12 * 3600
);

/// How long to hide an event the server matched to no send, on its `receive_count`th receive:
/// it may have beaten the edge's `submitted` report, which lands within seconds. 30 s, then
/// 2 min; `None` from the third receive on, when it is deleted (a deleted project's events are
/// unmatched forever, and must not pile up in the dead-letter queue).
pub fn unmatched_visibility(receive_count: u32) -> Option<u32> {
    match receive_count {
        0 | 1 => Some(30),
        2 => Some(120),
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
    /// Failed for our own reasons this round: in hand.
    pub retried: usize,
    /// Matched no send: hidden for a later receive, or deleted at the last.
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
    /// When it was received: a hold ends [`HOLD_MAX`] after.
    since: Instant,
    /// When its visibility was last set.
    hidden: Instant,
}

pub struct Poller {
    queue: Arc<dyn EventQueue>,
    verifier: Arc<SnsVerifier>,
    policy: Arc<dyn PolicyClient>,
    /// What failed for our own reasons, retried every round.
    held: Mutex<Vec<Held>>,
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
            held: Mutex::new(Vec::new()),
            now: crate::now_unix,
        }
    }

    /// Messages in hand now.
    pub fn holding(&self) -> usize {
        self.held.lock().unwrap().len()
    }

    /// One round: retry what is in hand, then (below [`HELD_MAX`]) receive and handle a batch.
    pub async fn pass(&self) -> anyhow::Result<PassStats> {
        let mut st = self.retry_held().await;
        if self.holding() < HELD_MAX {
            let msgs = self.queue.receive().await?;
            st.add(self.receive_batch(msgs).await);
        }
        self.tend_held().await;
        Ok(st)
    }

    /// Retry the held messages a chunk at a time, stopping at the first chunk in which every one
    /// failed again (our side is still down); the rest stay held untried.
    async fn retry_held(&self) -> PassStats {
        let mut todo = std::mem::take(&mut *self.held.lock().unwrap());
        let mut st = PassStats::default();
        while !todo.is_empty() {
            let rest = todo.split_off(todo.len().min(CHUNK));
            let chunk = std::mem::replace(&mut todo, rest);
            let n = chunk.len();
            let s = self.process(chunk).await;
            st.add(s);
            if s.retried == n {
                break;
            }
        }
        // Untried: still ours, and counted as retried (the server didn't take them).
        st.retried += todo.len();
        self.held.lock().unwrap().extend(todo);
        st
    }

    async fn receive_batch(&self, msgs: Vec<QueueMessage>) -> PassStats {
        let at = Instant::now();
        let batch: Vec<Held> = msgs
            .into_iter()
            .map(|msg| Held {
                msg,
                since: at,
                hidden: at,
            })
            .collect();
        let mut st = PassStats {
            received: batch.len(),
            ..PassStats::default()
        };
        st.add(self.process(batch).await);
        st
    }

    /// Handle `batch` [`CHUNK`] at a time, then act on each outcome.
    async fn process(&self, batch: Vec<Held>) -> PassStats {
        let mut st = PassStats::default();
        let now = (self.now)();
        let mut outcomes = Vec::with_capacity(batch.len());
        for chunk in batch.chunks(CHUNK) {
            outcomes.extend(
                futures_util::future::join_all(chunk.iter().map(|h| {
                    let work = handle(&self.verifier, &*self.policy, h.msg.body.as_bytes(), now);
                    async move {
                        tokio::time::timeout(HANDLE_TIMEOUT, work)
                            .await
                            .unwrap_or_else(|_| Outcome::Retry("no answer in time".into()))
                    }
                }))
                .await,
            );
        }
        let mut keep = Vec::new();
        for (h, outcome) in batch.into_iter().zip(outcomes) {
            let m = &h.msg;
            match outcome {
                Outcome::Done => {
                    st.deleted += 1;
                    self.delete(m).await;
                }
                Outcome::Unmatched => {
                    st.unmatched += 1;
                    match unmatched_visibility(m.receive_count) {
                        Some(secs) => self.hide(m, secs).await,
                        None => {
                            tracing::warn!(
                                sns_message_id = %sns_message_id(m.body.as_bytes()),
                                sqs_id = %m.id,
                                receives = m.receive_count,
                                "SES event matches no send; dropped"
                            );
                            st.deleted += 1;
                            self.delete(m).await;
                        }
                    }
                }
                Outcome::Retry(why) => {
                    st.retried += 1;
                    tracing::warn!(sqs_id = %m.id, receives = m.receive_count, error = %why, "SES event deferred; held");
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
        self.held.lock().unwrap().extend(keep);
        st
    }

    /// End of a round: let holds past [`HOLD_MAX`] lapse back to the queue, and renew the rest
    /// that are due.
    async fn tend_held(&self) {
        let held = std::mem::take(&mut *self.held.lock().unwrap());
        let mut keep = Vec::with_capacity(held.len());
        for mut h in held {
            if h.since.elapsed() >= HOLD_MAX {
                // Its visibility runs out within IN_HAND_SECS; the next receive holds it afresh.
                tracing::warn!(sqs_id = %h.msg.id, receives = h.msg.receive_count, "SES event still failing; back to the queue");
                continue;
            }
            if h.hidden.elapsed() >= RENEW_AFTER {
                self.hide(&h.msg, IN_HAND_SECS).await;
                h.hidden = Instant::now();
            }
            keep.push(h);
        }
        self.held.lock().unwrap().extend(keep);
    }

    async fn delete(&self, m: &QueueMessage) {
        if let Err(e) = self.queue.delete(&m.receipt).await {
            // It comes back and is reported again; the server answers `duplicate`.
            tracing::warn!(sqs_id = %m.id, error = %e, "SES event not deleted");
        }
    }

    async fn hide(&self, m: &QueueMessage, secs: u32) {
        if let Err(e) = self.queue.change_visibility(&m.receipt, secs).await {
            // It comes back when its current visibility ends instead.
            tracing::warn!(sqs_id = %m.id, error = %e, "SES event visibility not changed");
        }
    }

    /// Drain the queue until `stop` turns true (or its sender is dropped).
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        let mut failures = 0u32;
        loop {
            if *stop.borrow() {
                break;
            }
            let mut st = self.retry_held().await;
            let mut ok = true;
            if self.holding() < HELD_MAX {
                let got = tokio::select! {
                    r = self.queue.receive() => r,
                    _ = stop.wait_for(|s| *s) => break,
                };
                match got {
                    Ok(msgs) => st.add(self.receive_batch(msgs).await),
                    Err(e) => {
                        tracing::error!(error = %e, failures = failures + 1, "SES event queue receive failed");
                        ok = false;
                    }
                }
            }
            self.tend_held().await;
            if ok && st.retried == 0 {
                failures = 0;
                continue;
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
        let v: Vec<_> = (1..=4).map(unmatched_visibility).collect();
        assert_eq!(v, [Some(30), Some(120), None, None]);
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
