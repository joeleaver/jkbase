//! The loop that drains the event queue: receive, [`handle`] each message, act on the outcome.
//!
//! It never spins. An empty receive already waited 20 s (long poll); a failed receive, or a batch
//! with a message to retry, pauses before the next receive, doubling from 1 s to
//! [`RETRY_PAUSE_MAX`] with jitter, so a server or SQS outage costs a call a minute. Stopping is
//! clean: the stop signal is honoured while waiting and between messages, never mid-report, and
//! a message left unhandled just comes back after its visibility timeout.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use super::{EventQueue, Outcome, QueueMessage, handle, sns_message_id};
use crate::policy::PolicyClient;
use crate::sns::SnsVerifier;

/// Longest pause between receives after failures.
pub const RETRY_PAUSE_MAX: Duration = Duration::from_secs(60);
/// A retried message's first hidden time; each receive after multiplies it by 4.
const RETRY_VISIBILITY_BASE: u32 = 30;
/// Cap on a retried message's hidden time.
const RETRY_VISIBILITY_MAX: u32 = 2 * 3600;

/// How long to hide a message that failed for our own reasons, on its `receive_count`th receive:
/// 30 s, 2 min, 8 min, 32 min, then 2 h. With `maxReceiveCount` 5 that rides out about 40 minutes
/// of server outage before the fifth try, and nearly three hours before the dead-letter queue.
pub fn retry_visibility(receive_count: u32) -> u32 {
    let n = receive_count.clamp(1, 8) - 1;
    RETRY_VISIBILITY_BASE
        .saturating_mul(4u32.saturating_pow(n))
        .min(RETRY_VISIBILITY_MAX)
}

/// The pause after `failures` failed passes in a row: half of the doubled step plus a random half.
fn pause(failures: u32) -> Duration {
    let step = Duration::from_secs(1u64 << failures.clamp(1, 6)).min(RETRY_PAUSE_MAX);
    let mut b = [0u8; 2];
    let r = getrandom::getrandom(&mut b).map_or(0, |()| u16::from_le_bytes(b));
    step / 2 + step.mul_f64(f64::from(r) / f64::from(u16::MAX) / 2.0)
}

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PassStats {
    pub received: usize,
    pub deleted: usize,
    pub retried: usize,
    pub poisoned: usize,
}

pub struct Poller {
    queue: Arc<dyn EventQueue>,
    verifier: Arc<SnsVerifier>,
    policy: Arc<dyn PolicyClient>,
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
            now: crate::now_unix,
        }
    }

    /// One receive and every message in it.
    pub async fn pass(&self) -> anyhow::Result<PassStats> {
        let msgs = self.queue.receive().await?;
        let (_tx, stop) = watch::channel(false);
        Ok(self.process(msgs, &stop).await)
    }

    async fn process(&self, msgs: Vec<QueueMessage>, stop: &watch::Receiver<bool>) -> PassStats {
        let mut st = PassStats {
            received: msgs.len(),
            ..PassStats::default()
        };
        for m in msgs {
            if *stop.borrow() {
                break;
            }
            match handle(
                &self.verifier,
                &*self.policy,
                m.body.as_bytes(),
                (self.now)(),
            )
            .await
            {
                Outcome::Done => match self.queue.delete(&m.receipt).await {
                    Ok(()) => st.deleted += 1,
                    // It comes back and is reported again; the server answers `duplicate`.
                    Err(e) => tracing::warn!(sqs_id = %m.id, error = %e, "SES event not deleted"),
                },
                Outcome::Retry(why) => {
                    st.retried += 1;
                    let secs = retry_visibility(m.receive_count);
                    tracing::warn!(sqs_id = %m.id, receives = m.receive_count, retry_in = secs, error = %why, "SES event deferred");
                    if let Err(e) = self.queue.change_visibility(&m.receipt, secs).await {
                        // It comes back at the queue's own visibility timeout instead.
                        tracing::warn!(sqs_id = %m.id, error = %e, "SES event visibility not changed");
                    }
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
        st
    }

    /// Drain the queue until `stop` turns true (or its sender is dropped).
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        let mut failures = 0u32;
        loop {
            if *stop.borrow() {
                break;
            }
            let got = tokio::select! {
                r = self.queue.receive() => r,
                _ = stop.wait_for(|s| *s) => break,
            };
            let ok = match got {
                Ok(msgs) => {
                    let st = self.process(msgs, &stop).await;
                    st.retried == 0
                }
                Err(e) => {
                    tracing::error!(error = %e, failures = failures + 1, "SES event queue receive failed");
                    false
                }
            };
            if ok {
                failures = 0;
                continue;
            }
            failures = failures.saturating_add(1);
            tokio::select! {
                _ = tokio::time::sleep(pause(failures)) => {}
                _ = stop.wait_for(|s| *s) => break,
            }
        }
        tracing::info!("SES event poller stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_visibility_grows_to_two_hours() {
        let v: Vec<u32> = (0..=7).map(retry_visibility).collect();
        assert_eq!(v, [30, 30, 120, 480, 1920, 7200, 7200, 7200]);
        assert_eq!(retry_visibility(u32::MAX), 7200);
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
