//! The delivery worker (§4(d) "Queue"): due envelopes → server check → backend → report, one copy
//! per recipient. Letters from mailboxes go in one submission each, by a worker of their own
//! ([`letters`]), so neither kind waits for the other.
//!
//! One copy each, because SES reports a complaint against everyone the message went to at the
//! complainer's domain: with one recipient per provider id, only the person who complained can be
//! blamed. The copies are the same bytes, so `To`/`Cc` still name everybody.
//!
//! Delivery is at-least-once. SES has no idempotency key, and it replaces our `Message-ID` on
//! every submission, so nobody downstream can spot a repeat either. That one recipient gets a
//! second copy if the process dies between the provider's accept and the envelope recording it, or
//! if the accept's answer is lost (a timeout, a dropped connection) and the copy is retried. An
//! ordinary stop doesn't cause one: [`Worker::stop`] lets the copy in hand finish. What the worker
//! guarantees instead:
//! - once a provider id is recorded in the envelope, that copy is **never resubmitted**; only the
//!   `submitted` report is retried, and no other copy goes before the server has it;
//! - a pause (admin, gate, global) holds mail already spooled, because every copy asks `check`
//!   first, until the provider has lifted it too; and a refusal asks it again before it counts, as
//!   the provider refuses mail it isn't ready for like a bad message;
//! - nothing waits forever: a copy not handed off within [`HORIZON_SECS`] of the message's
//!   creation is reported `failed "expired"`;
//! - a server that is down or answers 5xx never costs mail: the envelope stays and the report is
//!   retried. A 4xx (409: "this can never apply") is final.

mod letters;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jkbase_common::mail_address::canonical_address;
use jkbase_common::mail_edge::CheckResponse;
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::backend::{DeliveryBackend, Submission, SubmitError};
use crate::policy::{PolicyClient, PolicyError};
use crate::spool::{Envelope, Report, Spool};

/// First retry delay after a temporary provider failure; doubles per attempt.
pub const BACKOFF_BASE_SECS: u64 = 30;
pub const BACKOFF_MAX_SECS: u64 = 3600;
/// From creation; past this an unsent message fails (§4(d): "up to 24 h").
pub const HORIZON_SECS: u64 = 24 * 3600;
/// A held (paused) message asks again after this at most.
pub const HOLD_SECS: u64 = 300;
/// And at least: most of what is held this young only waits for the provider to hear that a pause
/// is over.
pub const HOLD_MIN_SECS: u64 = 30;
/// The server was unreachable or answered 5xx: ask again after this.
pub const SERVER_RETRY_SECS: u64 = 30;
/// Submissions in flight at once.
pub const DEFAULT_CONCURRENCY: usize = 8;
/// Copies of one message sent before it goes back in the queue, so a message to many recipients
/// can't hold up everybody else's mail.
pub const COPIES_PER_TURN: usize = 10;
/// And no new copy of it starts this long into its turn, for when the provider is slow: new mail
/// waits for the turns in progress.
pub const TURN_MAX: Duration = Duration::from_secs(10);
/// With nothing to wake it, the loop looks for due work this often.
const POLL: Duration = Duration::from_secs(1);

/// Delay before attempt `attempts + 1`, given `attempts` temporary failures so far (≥ 1):
/// 30 s, 60 s, 120 s … capped at an hour.
pub fn backoff(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(16);
    (BACKOFF_BASE_SECS << shift).min(BACKOFF_MAX_SECS)
}

/// How long a held message waits before it asks again: as long as it has waited already, within
/// [`HOLD_MIN_SECS`] and [`HOLD_SECS`].
pub fn hold(env: &Envelope, now: u64) -> u64 {
    now.saturating_sub(env.created_unix)
        .clamp(HOLD_MIN_SECS, HOLD_SECS)
}

/// When to try a not-yet-sent message next: `now + delay`, but never past its horizon, so expiry
/// is reported on time rather than up to an hour late.
pub fn schedule(env: &Envelope, now: u64, delay: u64) -> u64 {
    now.saturating_add(delay)
        .min(env.created_unix.saturating_add(HORIZON_SECS))
}

/// What one tick did, for tests and logs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TickStats {
    /// Envelopes settled and removed from the spool.
    pub settled: usize,
    /// Envelopes kept for a later attempt.
    pub deferred: usize,
    /// Envelopes that used up their turn with copies still to send, due again at once.
    pub unfinished: usize,
    pub releases: usize,
}

/// Which envelopes a worker sends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    /// Apps' mail, and the releases of every kind.
    Apps,
    Letters,
}

struct Inner {
    lane: Lane,
    spool: Arc<Spool>,
    policy: Arc<dyn PolicyClient>,
    backend: Arc<dyn DeliveryBackend>,
    concurrency: usize,
    turn_max: Duration,
    stopping: AtomicBool,
}

#[derive(Clone)]
pub struct Worker {
    inner: Arc<Inner>,
    /// Kicked by the API after each accept, so new mail doesn't wait for the poll.
    wake: Arc<Notify>,
}

enum Outcome {
    Settled,
    Deferred,
    Unfinished,
}

impl Worker {
    pub fn new(
        spool: Arc<Spool>,
        policy: Arc<dyn PolicyClient>,
        backend: Arc<dyn DeliveryBackend>,
    ) -> Self {
        Self::on(Lane::Apps, DEFAULT_CONCURRENCY, spool, policy, backend)
    }

    fn on(
        lane: Lane,
        concurrency: usize,
        spool: Arc<Spool>,
        policy: Arc<dyn PolicyClient>,
        backend: Arc<dyn DeliveryBackend>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                lane,
                spool,
                policy,
                backend,
                concurrency,
                turn_max: TURN_MAX,
                stopping: AtomicBool::new(false),
            }),
            wake: Arc::new(Notify::new()),
        }
    }

    /// Another [`TURN_MAX`]. Before the worker is cloned or run.
    pub fn with_turn_max(mut self, turn_max: Duration) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("worker not shared yet")
            .turn_max = turn_max;
        self
    }

    /// Start no more copies, and have [`Worker::run`] return once those in hand are sent and
    /// recorded. What's left stays in the spool for the next process.
    pub fn stop(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    pub fn wake_handle(&self) -> Arc<Notify> {
        self.wake.clone()
    }

    /// Run on the wall clock until [`Worker::stop`].
    pub async fn run(self) {
        while !self.inner.stopping() {
            match self.tick(crate::now_unix()).await {
                Ok(stats) if stats.unfinished > 0 => continue,
                Ok(_) => {}
                Err(e) => tracing::error!(error = %e, "mail worker: spool read failed"),
            }
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(POLL) => {}
            }
        }
    }

    /// Process everything due at `now` (pending releases first), then return. Each envelope is
    /// handled by exactly one task per tick.
    pub async fn tick(&self, now: u64) -> Result<TickStats, crate::spool::SpoolError> {
        let clock = Clock {
            start_unix: now,
            started: Instant::now(),
        };
        let mut stats = TickStats::default();
        let mut due = self.inner.spool.due(now).await?;
        let mut waiting = 0;
        match self.inner.lane {
            Lane::Apps => {
                stats.releases = self.releases().await?;
                due.retain(|e| !e.letter);
            }
            Lane::Letters => (due, waiting) = letters::round(due),
        }
        let sem = Arc::new(Semaphore::new(self.inner.concurrency.max(1)));
        let mut set = JoinSet::new();
        for env in due {
            let inner = self.inner.clone();
            let permit = sem.clone().acquire_owned().await.expect("semaphore open");
            if self.inner.stopping() {
                break;
            }
            set.spawn(async move {
                let _permit = permit;
                match inner.lane {
                    Lane::Apps => inner.process(env, clock).await,
                    Lane::Letters => inner.letter(env, clock).await,
                }
            });
        }
        while let Some(r) = set.join_next().await {
            match r {
                Ok(Outcome::Settled) => stats.settled += 1,
                Ok(Outcome::Deferred) => stats.deferred += 1,
                Ok(Outcome::Unfinished) => stats.unfinished += 1,
                Err(e) => {
                    tracing::error!(error = %e, "mail worker task panicked");
                    stats.deferred += 1;
                }
            }
        }
        // The next round at once, but only if this one got something out of the way: a spool that
        // can't be written leaves everything due.
        if stats.settled > 0 {
            stats.unfinished += waiting;
        }
        Ok(stats)
    }

    /// Give back reservations for sends that never made it into the spool.
    async fn releases(&self) -> Result<usize, crate::spool::SpoolError> {
        let mut n = 0;
        for id in self.inner.spool.pending_releases().await? {
            if self.inner.stopping() {
                break;
            }
            match self.inner.policy.release(&id).await {
                // A 409 means it's already settled one way or another: nothing to give back.
                Ok(()) | Err(PolicyError::Final(_)) => {
                    self.inner.spool.clear_release(&id).await?;
                    n += 1;
                }
                Err(e) => tracing::warn!(send_id = %id, error = %e, "mail release deferred"),
            }
        }
        Ok(n)
    }
}

/// The time as a tick goes on: it can last minutes when the provider is slow, and each copy is
/// judged and scheduled at its own time.
#[derive(Clone, Copy)]
struct Clock {
    start_unix: u64,
    started: Instant,
}

impl Clock {
    fn now(&self) -> u64 {
        self.start_unix
            .saturating_add(self.started.elapsed().as_secs())
    }
}

impl Inner {
    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// One turn of one envelope: finish any unreported outcome, then send up to
    /// [`COPIES_PER_TURN`] copies.
    async fn process(&self, env: Envelope, clock: Clock) -> Outcome {
        match self.turn(env, clock).await {
            Ok(outcome) | Err(outcome) => outcome,
        }
    }

    /// `Err` ends the turn early; it isn't a fault.
    async fn turn(&self, mut env: Envelope, clock: Clock) -> Result<Outcome, Outcome> {
        let started = Instant::now();
        let mut now = clock.now();
        if let Some(r) = env.pending.take() {
            env = self.report(env, r, now).await?;
        }
        let mut body = None;
        for n in 0..COPIES_PER_TURN {
            let over = n > 0 && started.elapsed() >= self.turn_max;
            if env.recipients.is_empty() || over || self.stopping() {
                break;
            }
            now = clock.now();
            if now >= env.created_unix.saturating_add(HORIZON_SECS) {
                return self.fail_rest(env, "expired", now).await;
            }
            env = self.check(env, now).await?;
            let body = match &body {
                Some(b) => b,
                None => {
                    let read;
                    (env, read) = self.read_body(env, now).await?;
                    body.insert(read)
                }
            };
            // `check` can take a while too, and a copy started now might outlast the stop's grace.
            if self.stopping() {
                break;
            }
            env = self.send_next(env, body, clock).await?;
        }
        Ok(if env.recipients.is_empty() {
            self.settle(env).await
        } else {
            self.defer(env, now).await;
            Outcome::Unfinished
        })
    }

    /// `Err` if there is none to send, and the envelope is dealt with.
    async fn read_body(&self, env: Envelope, now: u64) -> Result<(Envelope, Vec<u8>), Outcome> {
        match self.spool.read_body(&env.send_id).await {
            Ok(b) => Ok((env, b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::error!(send_id = %env.send_id, "mail body missing from the spool");
                Err(match self.fail_rest(env, "spool_body_lost", now).await {
                    Ok(o) | Err(o) => o,
                })
            }
            Err(e) => {
                tracing::error!(send_id = %env.send_id, error = %e, "mail body unreadable");
                let next = schedule(&env, now, SERVER_RETRY_SECS);
                Err(self.defer(env, next).await)
            }
        }
    }

    /// May the next copy go? Leaves `env.recipients` as those the server still allows.
    async fn check(&self, env: Envelope, now: u64) -> Result<Envelope, Outcome> {
        let answer = self.policy.check(&env.send_id).await;
        self.judged(env, answer, now).await
    }

    /// What the server's `answer` means for `env`: `Ok` = go on with it.
    async fn judged(
        &self,
        mut env: Envelope,
        answer: Result<CheckResponse, PolicyError>,
        now: u64,
    ) -> Result<Envelope, Outcome> {
        let delay = match answer {
            Ok(CheckResponse::Proceed { recipients }) => {
                let allowed = allowed(&env.recipients, &recipients);
                if !allowed.is_empty() {
                    env.recipients = allowed;
                    return Ok(env);
                }
                tracing::error!(send_id = %env.send_id,
                    "mail check named only recipients this send doesn't have; not sending");
                SERVER_RETRY_SECS
            }
            Ok(CheckResponse::Hold { reason }) => {
                tracing::info!(send_id = %env.send_id, %reason, "mail held");
                hold(&env, now)
            }
            Ok(CheckResponse::Drop { reason }) => {
                // A person wrote a letter, and its record is what can tell them why it failed. If
                // the server has no record of it any more, this line is all there is.
                let why = if env.letter {
                    tracing::warn!(send_id = %env.send_id, %reason, "letter dropped by the server");
                    reason.as_str()
                } else {
                    tracing::info!(send_id = %env.send_id, %reason, "mail dropped by the server");
                    "dropped"
                };
                return Err(match self.fail_rest(env, why, now).await {
                    Ok(o) | Err(o) => o,
                });
            }
            Err(e) => {
                // A 4xx here is a protocol fault, not a verdict: keep the mail; the horizon
                // still ends it.
                tracing::warn!(send_id = %env.send_id, error = %e, "mail check failed");
                SERVER_RETRY_SECS
            }
        };
        let next = schedule(&env, now, delay);
        Err(self.defer(env, next).await)
    }

    /// Submit the first recipient's copy and report what became of it.
    async fn send_next(
        &self,
        mut env: Envelope,
        body: &[u8],
        clock: Clock,
    ) -> Result<Envelope, Outcome> {
        let recipient = env.recipients[0].clone();
        let sub = Submission {
            msg_id: &env.msg_id,
            raw: body,
            from: &env.from,
            recipients: std::slice::from_ref(&recipient),
            provider_tenant: &env.provider_tenant,
            configuration_set: &env.configuration_set,
        };
        let outcome = match self.backend.submit(&sub).await {
            Ok(id) => {
                tracing::info!(send_id = %env.send_id, provider_id = %id, "mail submitted");
                let r = Report::Submitted {
                    recipient,
                    provider_message_id: id,
                };
                self.record(&mut env, &r).await;
                r
            }
            Err(SubmitError::Temporary(code)) => {
                env.attempts = env.attempts.saturating_add(1);
                // Next time start with somebody else, in case it's this recipient's copy that
                // keeps failing.
                env.recipients.rotate_left(1);
                // From when it failed: a timeout can take longer than the first backoff.
                let next = schedule(&env, clock.now(), backoff(env.attempts));
                tracing::warn!(send_id = %env.send_id, %code, attempts = env.attempts,
                    "mail submit failed temporarily");
                return Err(self.defer(env, next).await);
            }
            // Not verified: like any refusal, it may pass if the identity was only just made.
            Err(SubmitError::Permanent(code) | SubmitError::NotVerified(code)) => {
                // Should it wait, the others' copies go first.
                env.recipients.rotate_left(1);
                env = self.refused(env, &code, clock.now()).await?;
                tracing::warn!(send_id = %env.send_id, %code, "mail refused by the provider");
                Report::Refused {
                    recipient,
                    reason: code,
                }
            }
        };
        env.attempts = 0;
        self.report(env, outcome, clock.now()).await
    }

    /// The provider refused, `code`: for good if the server says so. A pause that reached the
    /// provider while this was on its way there is refused alike, and so may be what comes right
    /// after a pause or an identity's making; nothing was accepted, so it can wait and go again. The
    /// server knows of those changes, and bounds the tries.
    async fn refused(&self, env: Envelope, code: &str, now: u64) -> Result<Envelope, Outcome> {
        tracing::info!(send_id = %env.send_id, %code, "mail refused; asking the server again");
        let answer = self.policy.check_refused(&env.send_id).await;
        self.judged(env, answer, now).await
    }

    /// Keep an accepted submission's id before reporting it: from here on it's never repeated.
    async fn record(&self, env: &mut Envelope, r: &Report) {
        env.pending = Some(r.clone());
        if let Err(e) = self.spool.update(env).await {
            tracing::error!(send_id = %env.send_id, error = %e,
                "mail: couldn't record the provider id; a crash now would resend");
        }
    }

    /// Tell the server `r`, and take the copies it settles off the envelope. `Err` when the server
    /// couldn't be told: `r` stays in the envelope and nothing more is sent until it lands.
    async fn report(&self, mut env: Envelope, r: Report, now: u64) -> Result<Envelope, Outcome> {
        let id = env.send_id.as_str();
        let (settled, told) = match &r {
            Report::Submitted {
                recipient,
                provider_message_id,
            } => {
                let told = self.policy.submitted(id, recipient, provider_message_id);
                (Some(std::slice::from_ref(recipient)), told.await)
            }
            Report::SubmittedLetter {
                recipients,
                provider_message_id: pid,
                message_id,
            } => {
                let written = message_id.as_deref();
                let told = self.policy.submitted_letter(id, recipients, pid, written);
                (Some(recipients.as_slice()), told.await)
            }
            Report::Refused { recipient, reason } => {
                let told = self.policy.failed(id, Some(recipient), reason);
                (Some(std::slice::from_ref(recipient)), told.await)
            }
            Report::Failed { reason } => (None, self.policy.failed(id, None, reason).await),
        };
        match told {
            Ok(()) => {}
            // The server will never record it: for `failed`, it's already settled; for
            // `submitted`, the send is gone or the provider id is a duplicate. Retrying can't
            // change that, and resubmitting would double-send. (With a duplicate, which SES
            // never issues, the server's record goes on waiting for this copy: accepted.)
            Err(PolicyError::Final(status)) => {
                if matches!(r, Report::Submitted { .. } | Report::SubmittedLetter { .. }) {
                    tracing::error!(send_id = %id, status, "mail submitted report refused");
                }
                // The send log won't say how this letter ended, so this line does.
                if let (true, Report::Failed { reason }) = (env.letter, &r) {
                    tracing::warn!(send_id = %id, status, %reason,
                        "letter failed, and the server's record can't show it");
                }
            }
            Err(e) => {
                tracing::warn!(send_id = %id, error = %e, "mail report deferred");
                env.pending = Some(r);
                return Err(self.defer(env, now + SERVER_RETRY_SECS).await);
            }
        }
        match settled {
            Some(to) => env.recipients.retain(|r| !to.contains(r)),
            None => env.recipients.clear(),
        }
        env.pending = None;
        Ok(env)
    }

    /// No copy still waiting will ever go.
    async fn fail_rest(&self, env: Envelope, why: &str, now: u64) -> Result<Outcome, Outcome> {
        let r = Report::Failed { reason: why.into() };
        let env = self.report(env, r, now).await?;
        Ok(self.settle(env).await)
    }

    async fn settle(&self, env: Envelope) -> Outcome {
        match self.spool.remove(&env).await {
            Ok(()) => Outcome::Settled,
            Err(e) => {
                // Left in the spool, it's re-reported next time (a 200 or 409, both settle it).
                tracing::error!(send_id = %env.send_id, error = %e, "mail spool remove failed");
                Outcome::Deferred
            }
        }
    }

    async fn defer(&self, mut env: Envelope, next: u64) -> Outcome {
        env.next_attempt_unix = next;
        if let Err(e) = self.spool.update(&env).await {
            tracing::error!(send_id = %env.send_id, error = %e, "mail spool update failed");
        }
        Outcome::Deferred
    }
}

/// The spooled recipients the server still allows, in the sender's own spelling. Only ever fewer
/// than the envelope holds: a copy already settled here isn't sent again whatever the server says.
fn allowed(spooled: &[String], server: &[String]) -> Vec<String> {
    spooled
        .iter()
        .filter(|r| canonical_address(r).is_some_and(|c| server.contains(&c)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(created: u64) -> Envelope {
        Envelope {
            send_id: "snd_1".into(),
            project_id: "p".into(),
            provider_tenant: "t".into(),
            configuration_set: "t".into(),
            msg_id: "msg_1".into(),
            from: "a@b.example".into(),
            recipients: vec![],
            size: 1,
            created_unix: created,
            attempts: 0,
            next_attempt_unix: created,
            pending: None,
            letter: false,
        }
    }

    #[test]
    fn backoff_doubles_from_30s_to_an_hour() {
        let got: Vec<u64> = (1..=9).map(backoff).collect();
        assert_eq!(got, [30, 60, 120, 240, 480, 960, 1920, 3600, 3600]);
        assert_eq!(backoff(0), 30);
        assert_eq!(backoff(u32::MAX), 3600);
    }

    #[test]
    fn only_recipients_both_sides_still_have_are_sent_to() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let spooled = v(&["Ann@Ex.example", "bob@ex.example"]);
        let both = v(&["ann@ex.example", "bob@ex.example"]);
        assert_eq!(allowed(&spooled, &both), spooled);
        assert_eq!(allowed(&spooled, &both[..1]), v(&["Ann@Ex.example"]));
        assert!(allowed(&spooled, &[]).is_empty());
        assert!(allowed(&spooled, &v(&["eve@ex.example"])).is_empty());
        let extra = v(&["ann@ex.example", "eve@ex.example"]);
        assert_eq!(allowed(&spooled, &extra), v(&["Ann@Ex.example"]));
    }

    #[test]
    fn schedule_never_passes_the_horizon() {
        let e = env(1000);
        assert_eq!(schedule(&e, 2000, 30), 2030);
        let end = 1000 + HORIZON_SECS;
        assert_eq!(schedule(&e, end - 10, 3600), end);
        assert_eq!(schedule(&e, u64::MAX, 30), end);
    }
}
