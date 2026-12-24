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
//! **Nothing goes to the project's event outbox:** that is for its app, and these are people's
//! letters.

use super::mail_sends::SendRecord;
use super::*;
use crate::mail::policy::day_of;
use jkbase_common::mail_address::canonical_address;
use jkbase_common::mail_edge::{EventOutcome, ProviderEventKind};
use std::collections::BTreeSet;

impl Store {
    /// Apply one event about `rec`, whose provider id was recorded for `sent_to`. The notification
    /// is already marked seen in `txn`, which this commits.
    pub(super) fn apply_personal_event_in(
        txn: redb::WriteTransaction,
        mut rec: SendRecord,
        sent_to: &BTreeSet<String>,
        kind: &ProviderEventKind,
        now: u64,
    ) -> Result<EventApplied> {
        let (tag, recipients) = match kind {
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
        if !fresh.is_empty() {
            Self::put_send_in(&txn, &rec)?;
        }
        txn.commit()?;
        Ok(EventApplied {
            outcome: EventOutcome::Applied,
            paused,
        })
    }
}
