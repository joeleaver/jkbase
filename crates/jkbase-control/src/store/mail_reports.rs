//! Managed mail: what the edge reports back about an authorized send (design §4(d)).
//!
//! The edge submits one copy per recipient, so `submitted` and `failed` each settle one
//! recipient: the provider id, the meter, the gate's count and the refund are all per copy, and a
//! send finishes when no copy is left. Every report is idempotent, because the edge repeats one
//! whose answer it lost.

use super::mail_sends::{MailDay, ReportOutcome, SendRecord, SendState, day_key, decode};
use super::*;
use crate::mail::policy::day_of;
use jkbase_common::mail_address::canonical_address;

impl SendRecord {
    /// Close the send if no copy is left to send.
    fn finish_if_done(&mut self, reason: &str, now: u64) {
        if !self.remaining().is_empty() {
            return;
        }
        self.state = if self.sent.is_empty() {
            SendState::Failed {
                reason: reason.to_string(),
                at: now,
            }
        } else {
            SendState::Submitted { at: now }
        };
    }
}

impl Store {
    /// Give back an authorized send's reservation (the edge couldn't spool it).
    pub fn release_mail_send(&self, send_id: &str, now: u64) -> Result<ReportOutcome> {
        let txn = self.db.begin_write()?;
        let Some(mut rec) = Self::get_send_in(&txn, send_id)? else {
            return Ok(ReportOutcome::Rejected);
        };
        match rec.state {
            // Nothing of a send that never reached the spool can have gone.
            SendState::Authorized if rec.sent.is_empty() => {}
            SendState::Released { .. } => return Ok(ReportOutcome::AlreadyDone),
            _ => return Ok(ReportOutcome::Rejected),
        }
        Self::unreserve_in(&txn, &rec, rec.remaining().len() as u64)?;
        rec.state = SendState::Released { at: now };
        Self::put_send_in(&txn, &rec)?;
        txn.commit()?;
        Ok(ReportOutcome::Applied)
    }

    /// `recipient`'s copy will never go (the provider refused it), or with `None`, no copy still
    /// waiting will (expired, or dropped at the pre-submit check). Their reservation is returned:
    /// the cap counts what reached the provider or may yet.
    pub fn fail_mail_send(
        &self,
        send_id: &str,
        recipient: Option<&str>,
        reason: &str,
        now: u64,
    ) -> Result<ReportOutcome> {
        let reason: String = reason
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect();
        let txn = self.db.begin_write()?;
        let Some(mut rec) = Self::get_send_in(&txn, send_id)? else {
            return Ok(ReportOutcome::Rejected);
        };
        let settled = match recipient {
            Some(r) => {
                let Some(r) = canonical_address(r) else {
                    return Ok(ReportOutcome::Rejected);
                };
                if rec.unsent.contains_key(&r) {
                    return Ok(ReportOutcome::AlreadyDone);
                }
                if !rec.awaits(&r) {
                    return Ok(ReportOutcome::Rejected);
                }
                vec![r]
            }
            None if matches!(rec.state, SendState::Failed { .. }) => {
                return Ok(ReportOutcome::AlreadyDone);
            }
            None => rec.remaining(),
        };
        if rec.state != SendState::Authorized {
            return Ok(ReportOutcome::Rejected);
        }
        Self::unreserve_in(&txn, &rec, settled.len() as u64)?;
        rec.unsent
            .extend(settled.into_iter().map(|r| (r, reason.clone())));
        rec.finish_if_done(&reason, now);
        Self::put_send_in(&txn, &rec)?;
        txn.commit()?;
        Ok(ReportOutcome::Applied)
    }

    /// Return `n` recipients of `rec`'s reservation to the day it was made on.
    pub(super) fn unreserve_in(
        txn: &redb::WriteTransaction,
        rec: &SendRecord,
        n: u64,
    ) -> Result<()> {
        let dk = day_key(&rec.mail_id, day_of(rec.created_unix));
        let mut daily = txn.open_table(MAIL_DAILY)?;
        let day: Option<MailDay> = match daily.get(dk.as_str())? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        if let Some(mut day) = day {
            day.reserved = day.reserved.saturating_sub(n);
            daily.insert(dk.as_str(), serde_json::to_vec(&day)?.as_slice())?;
        }
        Ok(())
    }

    /// The provider accepted `recipient`'s copy: record its message id (the only way events find
    /// their project, P0-MAIL-9, and the recipient they are about), count it toward the gate, and
    /// meter it — all in one commit.
    pub fn submitted_mail_send(
        &self,
        send_id: &str,
        recipient: &str,
        provider_message_id: &str,
        now: u64,
    ) -> Result<ReportOutcome> {
        if provider_message_id.is_empty() || provider_message_id.len() > 256 {
            return Ok(ReportOutcome::Rejected);
        }
        let Some(recipient) = canonical_address(recipient) else {
            return Ok(ReportOutcome::Rejected);
        };
        let txn = self.db.begin_write()?;
        let Some(mut rec) = Self::get_send_in(&txn, send_id)? else {
            return Ok(ReportOutcome::Rejected);
        };
        if rec.sent.get(&recipient).map(String::as_str) == Some(provider_message_id) {
            return Ok(ReportOutcome::AlreadyDone);
        }
        if rec.state != SendState::Authorized || !rec.awaits(&recipient) {
            return Ok(ReportOutcome::Rejected);
        }
        {
            let mut ids = txn.open_table(MAIL_PROVIDER_IDS)?;
            // A provider id is unique; one already naming another copy is a confused edge, not
            // something to overwrite (it would re-attribute that copy's events).
            if ids.get(provider_message_id)?.is_some() {
                return Ok(ReportOutcome::Rejected);
            }
            ids.insert(provider_message_id, send_id.as_bytes())?;
        }
        Self::bump_day_in(&txn, &rec.mail_id, day_of(now), rec.stream, |s| s.sent += 1)?;
        Self::add_mail_usage_in(&txn, &rec.project_id, now / 3600 * 3600, 1, rec.size)?;
        if let Some(list) = rec.list.as_deref() {
            let domain = rec.from.rsplit_once('@').map_or("", |(_, d)| d);
            Self::record_marketing_sent_in(
                &txn,
                &rec.mail_id,
                &rec.project_id,
                list,
                std::slice::from_ref(&recipient),
                domain,
                now,
            )?;
        }
        rec.sent.insert(recipient, provider_message_id.to_string());
        rec.finish_if_done("", now);
        Self::put_send_in(&txn, &rec)?;
        txn.commit()?;
        Ok(ReportOutcome::Applied)
    }
}
