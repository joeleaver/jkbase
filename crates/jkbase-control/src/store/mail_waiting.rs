//! Managed mail: why an accepted message hasn't gone yet, on its record for the owner's log
//! (design §4(d)), and how long a refusal by the provider may be taken for a passing one.
//!
//! The provider refuses what it isn't ready for with the code of a bad message, for some moments
//! after it confirmed a resumed tenant and for minutes after an identity was made. So a refusal
//! within [`SETTLING_SECS`] of such a change to the sender's own stream or domain is tried again,
//! for [`REFUSED_RETRY_SECS`] from the first one. Any other is final at once.

use super::mail_sends::{SendRecord, pause_message};
use super::*;
use crate::mail::policy::domain_within;
use jkbase_common::mail_edge::Stream;

/// How long after a change at the provider a refusal may still be about it.
pub const SETTLING_SECS: u64 = 30 * 60;
/// How long a refused message is tried again, from its first refusal. The edge asks at its own
/// pace, so the last try can be up to its longest wait (5 min) later.
pub const REFUSED_RETRY_SECS: u64 = 15 * 60;

/// Why a message waits, in words for its owner: nothing of the platform or of other projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    pub reason: String,
    /// Since when for this reason; of a refused message, its first refusal.
    pub since_unix: u64,
    /// The provider refused it, and it is tried again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
}

/// When what was refused `now` was `first` refused, if that may still pass; `None` = final.
/// `first`: the refusal on record. One from before the last change is no part of this one's.
pub(super) fn first_refusal(changed: Option<u64>, first: Option<u64>, now: u64) -> Option<u64> {
    let changed = changed.filter(|c| now.saturating_sub(*c) < SETTLING_SECS)?;
    // `changed > now`: the clock went back. The count goes on, or it would never end.
    let first = first.filter(|f| *f >= changed || changed > now);
    let first = first.unwrap_or(now);
    (now.saturating_sub(first) < REFUSED_RETRY_SECS).then_some(first)
}

impl MailProvisioned {
    /// The provider confirmed `stream`'s pause, or its end.
    pub fn pause_confirmed(&mut self, stream: Stream, paused: bool, now: u64) {
        self.provider_paused.insert(stream, paused);
        if !paused {
            self.changed.insert(stream, now);
        }
    }

    /// The last change at the provider that `stream`'s mail from the addresses `from` depends on.
    fn changed_for<'a>(&self, stream: Stream, from: impl Iterator<Item = &'a str>) -> Option<u64> {
        let domains: Vec<_> = from.filter_map(|a| Some(a.rsplit_once('@')?.1)).collect();
        let ours = |d: &str| domains.iter().any(|f| domain_within(f, d));
        self.identities
            .iter()
            .filter(|(d, _)| ours(d))
            .filter_map(|(_, id)| id.changed_unix)
            .chain(self.changed.get(&stream).copied())
            .max()
    }
}

impl SendRecord {
    /// Put why it waits on record. `false` = it says so already.
    pub(super) fn wait(&mut self, reason: String, now: u64) -> bool {
        let known = self.waiting.as_ref();
        if known.is_some_and(|w| !w.refused && w.reason == reason) {
            return false;
        }
        self.waiting = Some(Waiting {
            reason,
            since_unix: now,
            refused: false,
        });
        true
    }

    /// The provider refused a copy `now`. Whether it may be tried again, given the provider's
    /// `row`; then why it waits is on record.
    pub(super) fn refusal_may_pass(&mut self, row: &MailProvisioned, now: u64) -> bool {
        let from = std::iter::once(self.from.as_str()).chain(self.sender.as_deref());
        let changed = row.changed_for(self.stream, from);
        let before = self.waiting.as_ref().filter(|w| w.refused);
        let Some(first) = first_refusal(changed, before.map(|w| w.since_unix), now) else {
            return false;
        };
        self.waiting = Some(Waiting {
            reason: "the first try was refused; it is tried again for some minutes".into(),
            since_unix: first,
            refused: true,
        });
        true
    }

    /// It may go: nothing holds it any more. A refusal stays on record until the message is
    /// through, as the next one counts from it.
    pub(super) fn held_no_more(&mut self) {
        self.waiting.take_if(|w| !w.refused);
    }
}

impl Store {
    /// Why `rec` is held, for its owner. The verdict's own reason is for the platform's log.
    pub(super) fn held_for_in(txn: &redb::WriteTransaction, rec: &SendRecord) -> Result<String> {
        let global: GlobalOutbound = match txn.open_table(MAIL_GLOBAL)?.get("outbound")? {
            Some(v) => serde_json::from_slice(v.value())?,
            None => GlobalOutbound::default(),
        };
        if global.paused.is_some() {
            return Ok("sending is paused".into());
        }
        let o = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            &rec.project_id,
        )?;
        let pause = o.as_ref().and_then(|o| o.pause_for(rec.stream));
        Ok(match pause {
            Some(p) => pause_message(rec.stream, p),
            None => "sending isn't ready for this project yet; it goes as soon as it is".into(),
        })
    }
}
