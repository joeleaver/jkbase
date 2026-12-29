//! Managed mail (M2): the send ledger's readers and teardown: the worker's pre-submit re-check,
//! the owner's delivery log, dropping a project's sends, and the retention sweep (design §4(d),
//! §4(j)).

use super::mail_events::SNS_SEEN_RETENTION_SECS;
use super::mail_letter_notices::LetterFailure;
use super::mail_sends::{SendRecord, SendState, decode, pause_message};
use super::*;
use crate::mail::policy::{self, GATE_WINDOW_DAYS, day_of};

/// Day rows are kept for the gate's window plus today.
const DAY_RETENTION_DAYS: u64 = GATE_WINDOW_DAYS + 1;
use jkbase_common::mail_edge::{CheckResponse, Stream};

impl Store {
    /// The worker's pre-submit question: may this spooled send go now? A pause holds it (it
    /// still expires at the edge's retry horizon); a send whose project or approval is gone, or
    /// that is already settled, is dropped. The edge asks before every copy, and the answer names
    /// only the recipients whose copy hasn't gone. Those suppressed since the gate are taken off
    /// the send for good, in the same commit as their reservation, so lifting a suppression can't
    /// put one back on half-sent mail; a letter's writer gets a notice about them.
    pub fn check_mail_send(
        &self,
        send_id: &str,
        mail_suffix: &str,
        now: u64,
    ) -> Result<CheckResponse> {
        self.check_send(send_id, false, mail_suffix, now)
    }

    /// [`Self::check_mail_send`] after the provider refused a copy: `Proceed` = the refusal is
    /// final. It is held too while the refusal may pass (`mail_waiting.rs`).
    pub fn check_refused_mail_send(
        &self,
        send_id: &str,
        mail_suffix: &str,
        now: u64,
    ) -> Result<CheckResponse> {
        self.check_send(send_id, true, mail_suffix, now)
    }

    fn check_send(
        &self,
        send_id: &str,
        refused: bool,
        mail_suffix: &str,
        now: u64,
    ) -> Result<CheckResponse> {
        // A write transaction to share the gate's readers; committed only to drop recipients, or
        // when why the send waits has changed.
        let txn = self.db.begin_write()?;
        let Some(mut rec) = Self::get_send_in(&txn, send_id)? else {
            return Ok(CheckResponse::Drop {
                reason: "unknown send".into(),
            });
        };
        match rec.state {
            SendState::Authorized => {}
            // Only a newer build knows what became of this letter: not sent, not thrown away.
            SendState::Unknown if rec.stream == Stream::Personal => {
                return Ok(CheckResponse::Hold {
                    reason: "the letter's record is a newer server's".into(),
                });
            }
            _ => {
                return Ok(CheckResponse::Drop {
                    reason: "send already settled".into(),
                });
            }
        }
        let stop = match rec.stream {
            Stream::Personal => Self::letter_stopped_in(&txn, &rec, mail_suffix)?,
            Stream::Transactional | Stream::Marketing => {
                Self::app_send_stopped_in(&txn, &rec, mail_suffix)?
            }
        };
        if let Some(verdict) = stop {
            if matches!(verdict, CheckResponse::Hold { .. }) {
                let why = Self::held_for_in(&txn, &rec)?;
                if rec.wait(why, now) {
                    Self::put_send_in(&txn, &rec)?;
                    txn.commit()?;
                }
            }
            return Ok(verdict);
        }
        // Every stream: a recipient who bounced or complained since the gate is not mailed, and
        // the rest still are (decided 2026-12-17). `personal` heeds only its own refusals.
        let mut gone = Vec::new();
        for r in rec.remaining() {
            let blocked = match rec.stream {
                Stream::Transactional | Stream::Marketing => txn
                    .open_table(MAIL_SUPPRESSION)?
                    .get(suppression_key(&rec.mail_id, &r).as_str())?
                    .is_some(),
                Stream::Personal => {
                    Self::personal_refusal_in(&txn, &rec.mail_id, &r, now)?.is_some()
                }
            };
            if blocked {
                gone.push(r);
            }
        }
        let before = rec.waiting.clone();
        let cut = !gone.is_empty();
        if cut {
            rec.recipients.retain(|r| !gone.contains(r));
            Self::unreserve_in(&txn, &rec, gone.len() as u64)?;
            let why = LetterFailure::TakenOff;
            Self::note_letter_failed_in(&txn, &mut rec, &gone, why, |_| None, now)?;
            rec.suppressed.append(&mut gone);
        }
        let recipients = rec.remaining();
        let again = refused
            && !recipients.is_empty()
            && Self::provider_row_in(&txn, &rec)?.is_some_and(|p| rec.refusal_may_pass(&p, now));
        if !again {
            rec.held_no_more();
        }
        if cut || rec.waiting != before {
            Self::put_send_in(&txn, &rec)?;
            txn.commit()?;
        }
        if recipients.is_empty() {
            let reason = match rec.stream {
                Stream::Transactional | Stream::Marketing => {
                    "every recipient left is on the suppression list"
                }
                Stream::Personal => "every recipient left keeps bouncing",
            };
            return Ok(CheckResponse::Drop {
                reason: reason.into(),
            });
        }
        if again {
            return Ok(CheckResponse::Hold {
                reason: "refused soon after a change at the mail provider".into(),
            });
        }
        Ok(CheckResponse::Proceed { recipients })
    }

    /// What stops a letter that was accepted: the gate's own rule asked again
    /// ([`Self::letter_sender_in`]), that it is still the letter of the same mailbox (an address
    /// that moved to a colleague takes no mail along), and a pause the provider may still have.
    fn letter_stopped_in(
        txn: &redb::WriteTransaction,
        rec: &SendRecord,
        mail_suffix: &str,
    ) -> Result<Option<CheckResponse>> {
        let (project, tenant) = (&rec.project_id, &rec.tenant_id);
        Ok(
            match Self::letter_sender_in(txn, project, tenant, &rec.from, mail_suffix)? {
                Err(stop) => Some(stop.after_accept()),
                Ok(s) if s.outbound.mail_id != rec.mail_id => Some(CheckResponse::Drop {
                    reason: "outbound no longer approved".into(),
                }),
                Ok(s) if rec.mailbox.as_ref() != Some(&s.mailbox) => Some(CheckResponse::Drop {
                    reason: "the sender's address is another mailbox's now".into(),
                }),
                Ok(_) => match Self::provider_row_in(txn, rec)? {
                    Some(p) if p.takes(rec.stream) => None,
                    _ => Some(Self::provider_not_ready()),
                },
            },
        )
    }

    /// What the provider has for `rec`'s project.
    fn provider_row_in(
        txn: &redb::WriteTransaction,
        rec: &SendRecord,
    ) -> Result<Option<MailProvisioned>> {
        let table = txn.open_table(MAIL_PROVISIONED)?;
        let row: Option<MailProvisioned> = match table.get(rec.mail_id.as_str())? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        Ok(row.filter(|p| p.project_id == rec.project_id))
    }

    /// Ours to mend, by the provisioner: the mail waits for it.
    fn provider_not_ready() -> CheckResponse {
        CheckResponse::Hold {
            reason: "the mail provider isn't ready for this project's mail yet".into(),
        }
    }

    /// What stops an app's send that waited: a pause holds it, here or still at the provider, and
    /// so does what the provisioner has yet to make (again); anything else is for good.
    fn app_send_stopped_in(
        txn: &redb::WriteTransaction,
        rec: &SendRecord,
        mail_suffix: &str,
    ) -> Result<Option<CheckResponse>> {
        let o = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            &rec.project_id,
        )?;
        let Some(o) =
            o.filter(|o| o.approved() && o.mail_id == rec.mail_id && o.tenant_id == rec.tenant_id)
        else {
            return Ok(Some(CheckResponse::Drop {
                reason: "outbound no longer approved".into(),
            }));
        };
        let global: GlobalOutbound = match txn.open_table(MAIL_GLOBAL)?.get("outbound")? {
            Some(v) => decode(v.value())?,
            None => GlobalOutbound::default(),
        };
        if global.paused.is_some() {
            return Ok(Some(CheckResponse::Hold {
                reason: "paused platform-wide".into(),
            }));
        }
        if let Some(p) = o.pause_for(rec.stream) {
            return Ok(Some(CheckResponse::Hold {
                reason: pause_message(rec.stream, p),
            }));
        }
        // A send can wait up to a day: re-ask what the gate asked about the sender. A From domain
        // the project lost (and someone else may now hold), or a revoked key, stops it here
        // (P0-MAIL-2), instead of trusting that the provider was already re-pointed. A gateway
        // submission without `AUTH` (M3) was authorised on its VM's address and has no key to
        // revoke; real key ids (`JKMK…`) never equal its marker.
        let key_live = rec.key_id == super::GATEWAY_KEY_ID
            || txn
                .open_table(MAIL_KEYS_BY_PROJECT)?
                .get(format!("{}:{}", rec.project_id, rec.key_id).as_str())?
                .is_some();
        if !key_live {
            return Ok(Some(CheckResponse::Drop {
                reason: "the mail key was revoked".into(),
            }));
        }
        let all_within = |domains: &[String]| {
            std::iter::once(rec.from.as_str())
                .chain(rec.sender.as_deref())
                .all(|addr| policy::sending_domain(addr, domains, mail_suffix).is_some())
        };
        if !all_within(&Self::sendable_domains_in(txn, &rec.project_id, None)?) {
            return Ok(Some(CheckResponse::Drop {
                reason: "the From domain is no longer this project's".into(),
            }));
        }
        // A marketing send has one recipient, who may have left since the gate: an unsubscribe must
        // stop mail already waiting in the spool too (P0-MAIL-11).
        if let (Some(list), [rcpt]) = (rec.list.as_deref(), &rec.recipients[..])
            && let Some(what) = Self::unsub_blocks_in(txn, &rec.mail_id, rcpt, list)?
        {
            return Ok(Some(CheckResponse::Drop {
                reason: format!("the recipient unsubscribed from {what}"),
            }));
        }
        // Last: a verdict above is one whatever the provider has. A pause lifted here is lifted
        // there by the next provisioning pass, and until then it refuses for good.
        let ready = match Self::provider_row_in(txn, rec)? {
            Some(p) if p.takes(rec.stream) => {
                all_within(&Self::sendable_domains_in(txn, &rec.project_id, Some(&p))?)
            }
            _ => false,
        };
        Ok((!ready).then(Self::provider_not_ready))
    }

    /// The owner's delivery log, newest first (envelope metadata only). `failed_only` keeps the
    /// sends where any recipient's copy failed; of letters, also where a recipient was taken off.
    pub fn list_mail_sends(
        &self,
        project_id: &str,
        limit: usize,
        failed_only: bool,
    ) -> Result<Vec<SendRecord>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(MAIL_SENDS_BY_PROJECT)?;
        let sends = txn.open_table(MAIL_SENDS)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for entry in index.range(lo.as_str()..hi.as_str())?.rev() {
            let (_k, v) = entry?;
            let id = String::from_utf8_lossy(v.value()).into_owned();
            let Some(row) = sends.get(id.as_str())? else {
                continue;
            };
            let rec: SendRecord = decode(row.value())?;
            let failed = !rec.unsent.is_empty()
                || matches!(rec.state, SendState::Failed { .. })
                || (rec.stream == Stream::Personal && !rec.suppressed.is_empty());
            if rec.project_id != project_id || (failed_only && !failed) {
                continue;
            }
            out.push(rec);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Drop every send of a project (teardown), with their provider-id entries and the notices about
    /// letters.
    pub(super) fn drop_sends_for_project_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
    ) -> Result<()> {
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let keys: Vec<(String, String)> = txn
            .open_table(MAIL_SENDS_BY_PROJECT)?
            .range(lo.as_str()..hi.as_str())?
            .filter_map(|e| e.ok())
            .map(|(k, v)| {
                (
                    k.value().to_string(),
                    String::from_utf8_lossy(v.value()).into_owned(),
                )
            })
            .collect();
        for (k, id) in keys {
            Self::drop_send_in(txn, &id)?;
            txn.open_table(MAIL_SENDS_BY_PROJECT)?.remove(k.as_str())?;
        }
        Self::drop_letter_notices_in(txn, project_id)
    }

    pub(super) fn drop_send_in(txn: &redb::WriteTransaction, send_id: &str) -> Result<()> {
        let removed: Option<SendRecord> = match txn.open_table(MAIL_SENDS)?.remove(send_id)? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        if let Some(rec) = removed {
            let mut ids = txn.open_table(MAIL_PROVIDER_IDS)?;
            for id in rec.sent.values() {
                ids.remove(id.as_str())?;
            }
        }
        Ok(())
    }

    /// Retention sweep (§4(j)): sends past 30 days, day rows past the gate window, notification
    /// ids past their horizon, suppressions of `mail_id`s no outbound row holds any more, the
    /// `personal` stream's bounces once they count for nothing, notices nobody could be given, and the
    /// marketing tables' own retention (`mail_marketing.rs`).
    /// Returns the number of rows removed.
    pub fn gc_mail_ledger(&self, now: u64) -> Result<usize> {
        let txn = self.db.begin_write()?;
        let mut removed = 0usize;
        // Sends, through the per-project index (ordered by creation time within a project).
        let cutoff = now.saturating_sub(SEND_RETENTION_SECS);
        let stale: Vec<(String, String)> = txn
            .open_table(MAIL_SENDS_BY_PROJECT)?
            .iter()?
            .filter_map(|e| e.ok())
            .filter(|(k, _)| {
                let k = k.value();
                let created = k.rsplit(':').nth(1).and_then(|c| c.parse::<u64>().ok());
                created.is_some_and(|c| c < cutoff)
            })
            .map(|(k, v)| {
                (
                    k.value().to_string(),
                    String::from_utf8_lossy(v.value()).into_owned(),
                )
            })
            .collect();
        for (k, id) in stale {
            Self::drop_send_in(&txn, &id)?;
            txn.open_table(MAIL_SENDS_BY_PROJECT)?.remove(k.as_str())?;
            removed += 1;
        }
        // Day rows.
        let oldest_day = day_of(now).saturating_sub(DAY_RETENTION_DAYS);
        let stale: Vec<String> = txn
            .open_table(MAIL_DAILY)?
            .iter()?
            .filter_map(|e| e.ok())
            .map(|(k, _)| k.value().to_string())
            .filter(|k| {
                k.rsplit(':')
                    .next()
                    .and_then(|d| d.parse::<u64>().ok())
                    .is_none_or(|d| d < oldest_day)
            })
            .collect();
        for k in stale {
            txn.open_table(MAIL_DAILY)?.remove(k.as_str())?;
            removed += 1;
        }
        // Notification ids.
        let seen_cutoff = now.saturating_sub(SNS_SEEN_RETENTION_SECS);
        let stale: Vec<String> = txn
            .open_table(MAIL_SNS_SEEN)?
            .iter()?
            .filter_map(|e| e.ok())
            .filter(|(_, v)| {
                v.value()
                    .try_into()
                    .map(u64::from_le_bytes)
                    .map_or(true, |t| t < seen_cutoff)
            })
            .map(|(k, _)| k.value().to_string())
            .collect();
        for k in stale {
            txn.open_table(MAIL_SNS_SEEN)?.remove(k.as_str())?;
            removed += 1;
        }
        // Suppressions of a mail_id nobody holds (project deleted while a teardown step failed).
        let live: std::collections::BTreeSet<String> = txn
            .open_table(MAIL_OUTBOUND)?
            .iter()?
            .filter_map(|e| e.ok())
            .filter_map(|(_, v)| decode::<MailOutbound>(v.value()).ok())
            .map(|o| o.mail_id)
            .collect();
        let orphans: Vec<String> = txn
            .open_table(MAIL_SUPPRESSION)?
            .iter()?
            .filter_map(|e| e.ok())
            .map(|(k, _)| k.value().to_string())
            .filter(|k| k.split_once(':').is_none_or(|(id, _)| !live.contains(id)))
            .collect();
        for k in orphans {
            txn.open_table(MAIL_SUPPRESSION)?.remove(k.as_str())?;
            removed += 1;
        }
        removed += Self::gc_personal_bounces_in(&txn, now)?;
        removed += Self::gc_letter_notices_in(&txn, now)?;
        removed += Self::gc_marketing_in(&txn, now)?;
        txn.commit()?;
        Ok(removed)
    }
}
