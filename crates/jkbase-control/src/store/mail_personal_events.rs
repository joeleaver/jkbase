//! Managed mailboxes: what a provider event does on the `personal` stream
//! (docs/managed-mailboxes-design.md §6.3).
//!
//! One submission carries every recipient, so an event's id names the message and the event itself
//! names whom it is about: only recipients that id was recorded for count (P0-MAIL-9).
//!
//! **Nobody is suppressed.** A hard bounce counts toward the gate and, the third time within a week,
//! refuses that address for a week. A complaint counts once per message, however many are named:
//! the provider names everybody at the complainer's provider, so it may not be clear who.
//!
//! **Who wrote the letter gets a notice** ([`super::mail_letter_notices`]) for each recipient it
//! came back from, for good or not, and for all of them if the provider wouldn't send it.
//!
//! **Nothing goes to the project's event outbox:** that is for its app, and these are people's
//! letters.

use super::mail_letter_notices::LetterFailure;
use super::mail_sends::SendRecord;
use super::*;
use crate::mail::policy::day_of;
use jkbase_common::mail_address::canonical_address;
use jkbase_common::mail_edge::{EventOutcome, ProviderEvent, ProviderEventKind};
use std::collections::{BTreeMap, BTreeSet};

impl Store {
    /// Apply one event about `rec`, whose provider id was recorded for `sent_to`. The notification
    /// is already marked seen in `txn`, which this commits.
    pub(super) fn apply_personal_event_in(
        txn: WriteTxn,
        mut rec: SendRecord,
        sent_to: &BTreeSet<String>,
        ev: &ProviderEvent,
        now: u64,
    ) -> Result<EventApplied> {
        let (tag, recipients) = match &ev.kind {
            ProviderEventKind::Delivery { recipients } => ("delivery", &recipients[..]),
            ProviderEventKind::Bounce {
                permanent: true,
                recipients,
            } => ("bounce", &recipients[..]),
            ProviderEventKind::Complaint { recipients } => ("complaint", &recipients[..]),
            ProviderEventKind::Bounce {
                permanent: false, ..
            }
            | ProviderEventKind::Reject
            | ProviderEventKind::DeliveryDelay { .. }
            | ProviderEventKind::Other { .. } => ("", &[][..]),
        };
        let complained = rec.outcomes.iter().any(|o| o.starts_with("complaint:"));
        let fresh: BTreeSet<String> = recipients
            .iter()
            .filter_map(|r| canonical_address(r))
            .filter(|r| sent_to.contains(r) && rec.outcomes.insert(format!("{tag}:{r}")))
            .collect();
        let (mut bounces, mut complaints) = (0, 0);
        match tag {
            "bounce" => {
                bounces = fresh.len() as u64;
                for r in &fresh {
                    Self::add_personal_bounce_in(&txn, &rec.mail_id, r, now)?;
                }
            }
            "complaint" if !fresh.is_empty() && !complained => complaints = 1,
            _ => {}
        }
        let mut paused = None;
        if bounces + complaints > 0 {
            Self::bump_day_in(&txn, &rec.mail_id, day_of(now), rec.stream, |s| {
                s.hard_bounces += bounces;
                s.complaints += complaints;
            })?;
            if Self::run_gate_in(&txn, &rec.mail_id, &rec.project_id, rec.stream, now)? {
                paused = Some((rec.project_id.clone(), rec.stream));
            }
        }
        let failed = Self::letter_came_back_in(&txn, &mut rec, sent_to, ev, now)?;
        if !fresh.is_empty() || failed {
            Self::put_outcomes_in(&txn, &rec)?;
        }
        txn.commit()?;
        Ok(EventApplied {
            outcome: EventOutcome::Applied,
            paused,
        })
    }

    /// Notices for whom `ev` says that the letter failed; whether there are new ones.
    fn letter_came_back_in(
        txn: &redb::WriteTransaction,
        rec: &mut SendRecord,
        sent_to: &BTreeSet<String>,
        ev: &ProviderEvent,
        now: u64,
    ) -> Result<bool> {
        let (why, about) = match &ev.kind {
            ProviderEventKind::Reject => (LetterFailure::Rejected, sent_to.clone()),
            ProviderEventKind::Bounce {
                permanent,
                recipients,
            } => {
                let about = recipients.iter().filter_map(|r| canonical_address(r));
                let why = match permanent {
                    true => LetterFailure::Bounced,
                    false => LetterFailure::SentBack,
                };
                (why, about.filter(|r| sent_to.contains(r)).collect())
            }
            _ => return Ok(false),
        };
        let said: BTreeMap<String, &str> = ev
            .said
            .iter()
            .filter_map(|(r, words)| Some((canonical_address(r)?, words.as_str())))
            .collect();
        Self::note_letter_failed_in(txn, rec, &about, why, |r| said.get(r).copied(), now)
    }
}
