//! Letters: what people send from their mailboxes, on the `personal` stream
//! (docs/managed-mailboxes-design.md §6.2). One submission carries every recipient, so each of them
//! sees who else has it and nothing is uploaded twice; the provider gives one id for all.
//!
//! **A worker of its own.** A letter can be 25 MiB, and a round ends when its slowest upload does:
//! in the apps' worker, a project's photos would hold up everybody's password resets.
//!
//! **A round takes one letter from each project** that has any due, its oldest, so a project with a
//! full queue delays another's letter by at most one of its own.
//!
//! The guarantees are the apps' worker's (see [`super`]), for the letter as a whole: a provider id
//! once recorded, the letter is never submitted again.

use std::collections::HashMap;

use jkbase_common::mail_letter_ids::{LetterIdsFor, LetterIdsRequest, is_letter_id};

use super::*;
use crate::letter_ids::{Named, answer, head_len};
use crate::submit::message_id_of;

/// Uploads at once.
const CONCURRENCY: usize = 4;

/// The letters of the next round, one a project, and how many due ones wait for a later one.
pub(super) fn round(due: Vec<Envelope>) -> (Vec<Envelope>, usize) {
    let mut first: HashMap<String, Envelope> = HashMap::new();
    let mut waiting = 0;
    for e in due.into_iter().filter(|e| e.letter) {
        let age = |e: &Envelope| (e.created_unix, e.send_id.clone());
        match first.get_mut(&e.project_id) {
            None => {
                first.insert(e.project_id.clone(), e);
            }
            Some(f) => {
                waiting += 1;
                if age(&e) < age(f) {
                    *f = e;
                }
            }
        }
    }
    (first.into_values().collect(), waiting)
}

impl Worker {
    /// The worker of the letters in `spool`, beside [`Worker::new`]'s for everything else.
    pub fn letters(
        spool: Arc<Spool>,
        policy: Arc<dyn PolicyClient>,
        backend: Arc<dyn DeliveryBackend>,
    ) -> Self {
        Self::on(Lane::Letters, CONCURRENCY, spool, policy, backend)
    }
}

impl Inner {
    pub(super) async fn letter(&self, env: Envelope, clock: Clock) -> Outcome {
        match self.send_letter(env, clock).await {
            Ok(outcome) | Err(outcome) => outcome,
        }
    }

    /// The letter as its recipients can follow it: earlier ones that it names are known to them by the
    /// provider's ids ([`crate::letter_ids`]). The provider signs what it gets, so no signature is
    /// touched.
    async fn with_provider_ids(&self, env: &Envelope, body: Vec<u8>) -> Vec<u8> {
        let Some(n) = head_len(&body) else {
            return body;
        };
        let named = Named::find(&body[..n], |id| Some(id.to_string()));
        if named.ids.is_empty() {
            return body;
        }
        let req = LetterIdsRequest {
            of: LetterIdsFor::Letter {
                send_id: env.send_id.clone(),
            },
            ids: named.ids.clone(),
        };
        let ids = answer(&env.send_id, self.policy.letter_ids(&req)).await;
        let theirs = |id: &str| self.backend.message_id(ids.get(id)?);
        match named.replaced(&body[..n], theirs) {
            Some(mut new) => {
                new.extend_from_slice(&body[n..]);
                new
            }
            None => body,
        }
    }

    async fn send_letter(&self, mut env: Envelope, clock: Clock) -> Result<Outcome, Outcome> {
        let now = clock.now();
        if let Some(r) = env.pending.take() {
            env = self.report(env, r, now).await?;
        }
        if env.recipients.is_empty() {
            return Ok(self.settle(env).await);
        }
        if now >= env.created_unix.saturating_add(HORIZON_SECS) {
            return self.fail_rest(env, "expired", now).await;
        }
        // Who it still goes to: those refused since it was accepted are off it.
        let env = self.check(env, now).await?;
        let (mut env, body) = self.read_body(env, now).await?;
        let body = self.with_provider_ids(&env, body).await;
        if self.stopping() {
            return Err(self.defer(env, now).await);
        }
        let sub = Submission {
            msg_id: &env.msg_id,
            raw: &body,
            from: &env.from,
            recipients: &env.recipients,
            provider_tenant: &env.provider_tenant,
            configuration_set: &env.configuration_set,
        };
        match self.backend.submit(&sub).await {
            Ok(id) => {
                tracing::info!(send_id = %env.send_id, provider_id = %id, "letter submitted");
                let r = Report::SubmittedLetter {
                    recipients: env.recipients.clone(),
                    provider_message_id: id,
                    message_id: message_id_of(&body).filter(|i| is_letter_id(i)),
                };
                self.record(&mut env, &r).await;
                let env = self.report(env, r, clock.now()).await?;
                Ok(self.settle(env).await)
            }
            Err(SubmitError::Temporary(code) | SubmitError::NotVerified(code)) => {
                env.attempts = env.attempts.saturating_add(1);
                let next = schedule(&env, clock.now(), backoff(env.attempts));
                tracing::warn!(send_id = %env.send_id, %code, attempts = env.attempts,
                    "letter submit failed temporarily");
                Err(self.defer(env, next).await)
            }
            // Refused as one, as it was sent: for every recipient.
            Err(SubmitError::Permanent(code)) => {
                let env = self.refused(env, &code, clock.now()).await?;
                tracing::warn!(send_id = %env.send_id, %code, "letter refused by the provider");
                self.fail_rest(env, &code, clock.now()).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(id: &str, project: &str, created_unix: u64, letter: bool) -> Envelope {
        Envelope {
            send_id: id.into(),
            project_id: project.into(),
            provider_tenant: "t".into(),
            configuration_set: "t".into(),
            msg_id: "msg_1".into(),
            from: "a@b.example".into(),
            recipients: vec![],
            size: 1,
            created_unix,
            attempts: 0,
            next_attempt_unix: created_unix,
            pending: None,
            letter,
        }
    }

    #[test]
    fn a_round_takes_each_projects_oldest_letter() {
        let due = vec![
            env("snd_1", "a", 30, true),
            env("snd_2", "a", 10, true),
            env("snd_3", "a", 10, true),
            env("snd_4", "b", 40, true),
            env("snd_5", "c", 1, false),
        ];
        let (now, waiting) = round(due);
        let mut ids: Vec<_> = now.iter().map(|e| e.send_id.as_str()).collect();
        ids.sort();
        assert_eq!((ids, waiting), (vec!["snd_2", "snd_4"], 2));
    }
}
