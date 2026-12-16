//! The loop that drains the event queue: retry what is in hand, receive a batch, [`handle`] it,
//! act on each outcome. What fails for our own reasons, and what the server matched to no send
//! yet, is *held* rather than handed back (the module doc of [`super`] says why receives are what
//! must be saved).
//!
//! It never spins. An empty receive already waited 20 s (long poll); a failed receive, or a round
//! that leaves failed messages in hand while our side looks down (below), pauses before the next,
//! doubling from 1 s to [`RETRY_PAUSE_MAX`] with jitter, so a server or SQS outage costs a call a
//! minute (and a batched visibility renewal per ten messages in hand every [`RENEW_AFTER`]).
//! Stopping is quick: the stop signal cuts a long poll or a pause short and is checked between
//! chunks, and whatever was in hand comes back after its visibility.
//!
//! **A held message never reappears while held.** Visibility is renewed before every chunk, after
//! every receive, after every health ask and at the end of every round, so the longest gap
//! between two renewals is one step (a chunk, a receive, a health ask or a pause, each with its
//! own deadline) and the const assert below
//! keeps that, plus a whole renewal pass, a minute inside [`IN_HAND_SECS`].
//!
//! **One project can't hold up another's.** The hand is shared by project (the event's SES
//! tenant, see [`super::share`]), and one project's failures never stop the receive:
//! - Retries go round-robin by project, a [`CHUNK`] at a time, so another project's held event is
//!   in the first chunk however many one project has stuck. A round stops at the first chunk in
//!   which every one failed (up to ten projects: our side, not one of them) or after
//!   [`RETRY_ROUND_MAX`].
//! - Past [`HELD_MAX`] in hand, the project with the most in hand *parks* its worst: the message's
//!   visibility is set to the rest of its hold and it leaves the hand, with a `warn!`. A parked
//!   receive costs what a held one does (one per [`HOLD_MAX`]); it just isn't retried until it
//!   comes back. So a project whose events always fail (a per-project 5xx) rides its own five
//!   receives into the dead-letter queue, while every other project's events are received and
//!   applied as before, a round or two after they arrive.
//! - Only when our side looks down for everyone does the receive stop at [`HELD_MAX`]: since the
//!   server last answered any event, events of two or more projects failed and the server
//!   doesn't answer a health check ([`PolicyClient::health`], asked only then), or an envelope
//!   couldn't be verified. Then nothing is parked: a whole outage holds everything in hand, and
//!   the rest waits in the queue, unreceived and spending nothing, until the server answers a
//!   retry. One project's failures, however many, never look like this: alone they say nothing
//!   about the rest, so the receive goes on and finds out. Nor do several projects' failures
//!   while the server answers: those projects are what fails, and their excess is parked.
//!
//! Sharing by "the largest gives up first" needs no quota per project, and a project below
//! everyone else's share is never parked. What remains: a whole outage while only one project's
//! events are arriving looks like that project failing, so its events past [`HELD_MAX`] are
//! parked and come back when their hold ends rather than when the server does (no extra receive,
//! only later). Likewise a server that answers its health check but fails every event (a bug in
//! applying them) looks like many projects failing: the largest are parked and the backlog is
//! received at one receive per [`HOLD_MAX`], so it reaches the dead-letter queue in about 55 h
//! instead of waiting unreceived. Nothing is lost; redrive it once the bug is fixed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::share::{self, Held};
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
/// How long one receive is held, in hand or parked. SQS keeps a receive in flight at most 12 h;
/// holding past this lets it lapse, so the next receive (which counts) takes it up again.
pub const HOLD_MAX: Duration = Duration::from_secs(11 * 3600);
/// Most messages in hand, past a receive's batch: beyond it the largest share is parked, or,
/// with our side down for everyone, nothing new is received. SQS allows 120 000 in flight, and an
/// SNS envelope is at most 256 KiB, so the hand is at most ~250 MiB.
pub const HELD_MAX: usize = 1000;
/// A held message's visibility is renewed once this old.
pub const RENEW_AFTER: Duration = Duration::from_secs(90);
/// Messages handled at once, and renewed per call (SQS's batch limit).
pub const CHUNK: usize = 10;
/// Renewal calls in flight at once.
const RENEW_CONCURRENCY: usize = 20;

/// A failed renewal is asked again this much later, not before every chunk.
const RENEW_RETRY: Duration = Duration::from_secs(15);

// A message renewed at t (asked then, so its visibility runs to at least t + IN_HAND_SECS) is
// due at t + RENEW_AFTER, and renewed at the next renewal point, at most one step later (a pause,
// a receive, or a chunk's handling plus its deletes and parking), within one renewal pass
// (everything in hand, at most HELD_MAX + CHUNK, ten to a call, RENEW_CONCURRENCY calls at once,
// each at most MUTATE_MAX). That is 90 + 60 + 60 = 210 s of the 300, and the assert keeps at
// least a minute spare. And a hold's last renewal stays inside SQS's 12 h.
const RENEW_PASS_MAX: u64 =
    (HELD_MAX + CHUNK).div_ceil(CHUNK * RENEW_CONCURRENCY) as u64 * MUTATE_MAX.as_secs();
const STEP_MAX: u64 = {
    let chunk = HANDLE_TIMEOUT.as_secs() + 2 * MUTATE_MAX.as_secs();
    let a = if RETRY_PAUSE_MAX.as_secs() > RECEIVE_MAX.as_secs() {
        RETRY_PAUSE_MAX.as_secs()
    } else {
        RECEIVE_MAX.as_secs()
    };
    if a > chunk { a } else { chunk }
};
const _: () = assert!(
    RENEW_AFTER.as_secs() + STEP_MAX + RENEW_PASS_MAX + 60 <= IN_HAND_SECS as u64
        && RENEW_RETRY.as_secs() < RENEW_AFTER.as_secs()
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

/// How long a message that failed for our own reasons `failures` times waits before it is tried
/// again: [`pause`]'s doubling, per message. The count lives as long as the message is in hand (an
/// answer in between doesn't reset it), so a message that keeps failing stays at the long wait.
pub fn retry_wait(failures: u32) -> Duration {
    pause(failures)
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
    /// Failed for our own reasons this round, or not tried: in hand (or parked, below).
    pub retried: usize,
    /// Matched no send: in hand for a later try, or deleted at the last.
    pub unmatched: usize,
    pub poisoned: usize,
    /// Over its project's share of the hand: back in the queue, hidden for the rest of its hold.
    pub parked: usize,
}

impl PassStats {
    fn add(&mut self, o: PassStats) {
        self.received += o.received;
        self.deleted += o.deleted;
        self.retried += o.retried;
        self.unmatched += o.unmatched;
        self.poisoned += o.poisoned;
        self.parked += o.parked;
    }
}

/// How a round ended.
enum Round {
    Done {
        st: PassStats,
        polled: bool,
        down: bool,
    },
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
    /// When the server last answered an event (see [`share::looks_down`]).
    last_answer: Mutex<Option<Instant>>,
    /// When the server last answered a health check ([`PolicyClient::health`]).
    server_up: Mutex<Option<Instant>>,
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
            last_answer: Mutex::new(None),
            server_up: Mutex::new(None),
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
            if let Some(f) = &mut h.failed_at {
                *f -= d;
            }
        }
        for t in [&self.last_answer, &self.server_up] {
            if let Some(a) = &mut *t.lock().unwrap() {
                *a -= d;
            }
        }
    }

    /// Whether our side looks down for everyone (the module doc).
    fn down(&self) -> bool {
        let last = *self.last_answer.lock().unwrap();
        let up = *self.server_up.lock().unwrap();
        share::looks_down(&self.held.lock().unwrap(), last, up)
    }

    /// [`Self::down`], but asking the server first when only failures it could explain say so:
    /// several projects' events failing while the server answers is those projects' failure,
    /// not an outage, and must not stop the receive for everyone else. Asked at most once a
    /// round before the receive and once after it, and only with the hand full.
    async fn down_after_asking(&self) -> bool {
        if !self.down() {
            return false;
        }
        let at = Instant::now();
        let answered = matches!(
            tokio::time::timeout(HANDLE_TIMEOUT, self.policy.health()).await,
            Ok(Ok(()))
        );
        // The ask was a step of its own.
        self.renew_due().await;
        if !answered {
            return true;
        }
        *self.server_up.lock().unwrap() = Some(at);
        self.down()
    }

    /// One round, as [`Self::run`] does it: retry what is due in hand, receive and handle a batch
    /// (unless our side is down for everyone and the hand is full), and park what is over share.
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
        let polled = self.holding() < HELD_MAX || !self.down_after_asking().await;
        if polled {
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
        // Over the share only if the receive went on, which needed the server up (or a hand not
        // yet full): ask again rather than read this round's new failures as an outage.
        let down = if self.holding() > HELD_MAX {
            self.down_after_asking().await
        } else {
            self.down()
        };
        if !down {
            st.parked += self.park_over_share().await;
        }
        self.renew_due().await;
        Round::Done { st, polled, down }
    }

    /// Put a received batch in hand, due now. A message already in hand (its visibility lapsed
    /// and it came back) keeps what it learned (its unmatched answers, key and failures) but
    /// takes the new receipt.
    fn take_in(&self, msgs: Vec<QueueMessage>) -> Vec<String> {
        let at = Instant::now();
        let mut held = self.held.lock().unwrap();
        msgs.into_iter()
            .map(|msg| {
                let id = msg.id.clone();
                let old = held.remove(&id);
                held.insert(
                    id.clone(),
                    Held {
                        msg,
                        since: at,
                        hidden: at,
                        not_before: at,
                        unmatched: old.as_ref().map_or(0, |h| h.unmatched),
                        failures: old.as_ref().map_or(0, |h| h.failures),
                        failed_at: old.as_ref().and_then(|h| h.failed_at),
                        key: old.and_then(|h| h.key),
                    },
                );
                id
            })
            .collect()
    }

    /// Retry what in hand is due, round-robin by project ([`share::round_robin`]), a chunk at a
    /// time, stopping at the first chunk in which every one failed again (our side is still
    /// down), after [`RETRY_ROUND_MAX`], or on `stop`.
    async fn retry_held(&self, stop: &watch::Receiver<bool>) -> PassStats {
        let now = Instant::now();
        let ids = share::round_robin(&self.held.lock().unwrap(), now);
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
        let handled = futures_util::future::join_all(batch.iter().map(|h| {
            handle(
                &self.verifier,
                &*self.policy,
                h.msg.body.as_bytes(),
                now,
                HANDLE_TIMEOUT,
            )
        }))
        .await;
        // One instant for the whole chunk: an answer and a failure in the same chunk are
        // simultaneous, so the failure alone doesn't make our side look down.
        let at = Instant::now();
        if handled.iter().any(|r| r.answered) {
            *self.last_answer.lock().unwrap() = Some(at);
        }
        let mut st = PassStats::default();
        let mut keep = Vec::new();
        let mut deletes = Vec::new();
        for (mut h, r) in batch.into_iter().zip(handled) {
            h.key = r.key;
            let m = &h.msg;
            match r.outcome {
                Outcome::Done => {
                    st.deleted += 1;
                    deletes.push(h.msg);
                }
                Outcome::Unmatched => {
                    st.unmatched += 1;
                    h.unmatched += 1;
                    h.failed_at = None;
                    match unmatched_wait(h.unmatched) {
                        Some(wait) => {
                            h.not_before = at + wait;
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
                    tracing::warn!(sqs_id = %m.id, receives = m.receive_count, key = ?h.key, error = %why, "SES event deferred; held");
                    h.failures += 1;
                    h.failed_at = Some(at);
                    // Backed off per message, so a server that answers its health check but fails
                    // these events isn't asked again for them every round (`run` pauses only when
                    // our side is down for everyone); the rest of the queue still flows.
                    h.not_before = at + retry_wait(h.failures);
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

    /// Park what is over share ([`share::over_share`]) until at most [`HELD_MAX`] are in hand:
    /// hidden for the rest of its hold (what failed) or of its wait (what waits on an unmatched
    /// grace), at least [`IN_HAND_SECS`], so it costs no receive a hold wouldn't. If SQS doesn't
    /// take the change it comes back within its last visibility instead, one receive sooner.
    async fn park_over_share(&self) -> usize {
        let parked: Vec<Held> = {
            let mut held = self.held.lock().unwrap();
            let ids = share::over_share(&held, HELD_MAX);
            ids.iter().filter_map(|id| held.remove(id)).collect()
        };
        let now = Instant::now();
        futures_util::future::join_all(parked.iter().map(|h| async move {
            let rest = match h.failed_at {
                Some(_) => HOLD_MAX.saturating_sub(now.saturating_duration_since(h.since)),
                None => h.not_before.saturating_duration_since(now),
            };
            let secs = rest.as_secs().clamp(u64::from(IN_HAND_SECS), HOLD_MAX.as_secs()) as u32;
            let m = &h.msg;
            tracing::warn!(sqs_id = %m.id, receives = m.receive_count, key = ?h.key, failures = h.failures, secs, "SES event over its project's share of the hand; parked in the queue");
            let r = tokio::time::timeout(MUTATE_MAX, self.queue.change_visibility(&m.receipt, secs))
                .await;
            if let Some(e) = match r {
                Ok(r) => r.err(),
                Err(_) => Some(anyhow::anyhow!("no answer in time")),
            } {
                tracing::warn!(sqs_id = %m.id, error = %e, "SES event not parked; back within its visibility");
            }
        }))
        .await;
        parked.len()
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
            // Due again in RENEW_RETRY, not before every chunk. Its last visibility may have as
            // little as IN_HAND_SECS - (RENEW_AFTER + step + pass) left, so a renewal SQS keeps
            // refusing can let it come back and spend a receive: SQS failing, not our outage. If
            // the clock can't go back that far (just after boot), it stays due as it is.
            let Some(retry_at) = at.checked_sub(RENEW_AFTER - RENEW_RETRY) else {
                continue;
            };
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
                // Something held while our side is up for the rest: one project's trouble, which
                // mustn't slow the receive for everyone else.
                Round::Done { st, polled, down } if polled && (st.retried == 0 || !down) => {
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
