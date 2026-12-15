//! Managed mail (M2): provider events, the suppression list and the reputation gate (design §4(e),
//! §4(f)).
//!
//! An event reaches a project only through the provider message id recorded at `submitted`
//! (P0-MAIL-9): a recipient named in an event counts only if it was on that send, so a forged or
//! confused event can't suppress, or count against, an address the project never mailed. Each
//! (kind, recipient) counts once per send, and the notification id is recorded in the same commit
//! that applies the event, so an SNS retry after a crash still lands and a replay changes nothing.

use super::mail_sends::{
    MailDay, SendRecord, SendState, StreamDay, day_key, decode, suppression_key,
};
use super::*;
use crate::mail::policy::{self, GATE_WINDOW_DAYS, GateCounts, GateVerdict, day_of};
use jkbase_common::mail_edge::{
    EventOutcome, ProviderEvent, ProviderEventKind, Stream, fold_address,
};

/// How long an applied notification id is remembered: a day past the edge's freshness window
/// (`jkbase_mail::sns::MAX_AGE_SECS`, 18 days, so a replay the edge still accepts is recognised);
/// the per-send outcome set makes a later replay harmless anyway.
pub const SNS_SEEN_RETENTION_SECS: u64 = 19 * 86_400;
/// Day rows are kept for the gate's window plus today.
const DAY_RETENTION_DAYS: u64 = GATE_WINDOW_DAYS + 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionReason {
    HardBounce,
    Complaint,
    #[serde(other)]
    Unknown,
}

impl SuppressionReason {
    pub fn as_str(self) -> &'static str {
        match self {
            SuppressionReason::HardBounce => "hard bounce",
            SuppressionReason::Complaint => "complaint",
            SuppressionReason::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Suppression {
    pub address: String,
    pub reason: SuppressionReason,
    pub added_unix: u64,
    /// The send whose event put it here.
    pub send_id: String,
}

/// What applying one event did.
#[derive(Debug, PartialEq, Eq)]
pub struct EventApplied {
    pub outcome: EventOutcome,
    /// The gate paused this (project, stream) just now: the provisioner should pause it at the
    /// provider too (belt and braces), and the owner be told.
    pub paused: Option<(String, Stream)>,
}

impl Store {
    /// Whether the store takes a write (an empty write transaction): the mail edge's health check.
    pub fn mail_store_health(&self) -> Result<()> {
        self.db.begin_write()?.commit()?;
        Ok(())
    }

    /// Apply one authenticated provider event.
    pub fn apply_mail_event(&self, ev: &ProviderEvent, now: u64) -> Result<EventApplied> {
        let applied = |outcome| {
            Ok(EventApplied {
                outcome,
                paused: None,
            })
        };
        if ev.notification_id.is_empty() || ev.notification_id.len() > 128 {
            return applied(EventOutcome::Unknown);
        }
        let txn = self.db.begin_write()?;
        if txn
            .open_table(MAIL_SNS_SEEN)?
            .get(ev.notification_id.as_str())?
            .is_some()
        {
            return applied(EventOutcome::Duplicate);
        }
        // No send has this provider id *yet*: the event may have beaten the edge's `submitted`
        // report, so nothing is committed (the id isn't marked seen) and the edge retries it a
        // few times before giving up. The transaction is dropped unwritten.
        let send_id = txn
            .open_table(MAIL_PROVIDER_IDS)?
            .get(ev.provider_message_id.as_str())?
            .map(|v| String::from_utf8_lossy(v.value()).into_owned());
        let Some(send_id) = send_id else {
            return applied(EventOutcome::Unknown);
        };
        let Some(mut rec) = Self::get_send_in(&txn, &send_id)? else {
            return applied(EventOutcome::Unknown);
        };
        if !matches!(&rec.state, SendState::Submitted { provider_message_id, .. } if *provider_message_id == ev.provider_message_id)
        {
            return applied(EventOutcome::Unknown);
        }
        txn.open_table(MAIL_SNS_SEEN)?
            .insert(ev.notification_id.as_str(), now.to_le_bytes().as_slice())?;
        let (tag, reason, recipients): (&str, Option<SuppressionReason>, &[String]) = match &ev.kind
        {
            ProviderEventKind::Delivery { recipients } => ("delivery", None, recipients),
            ProviderEventKind::Bounce {
                permanent: true,
                recipients,
            } => ("bounce", Some(SuppressionReason::HardBounce), recipients),
            ProviderEventKind::Complaint { recipients } => {
                ("complaint", Some(SuppressionReason::Complaint), recipients)
            }
            // Transient bounces, delays, rejects and the rest are recorded by the provider and
            // in our log only through the send's state; they move no counter.
            _ => {
                txn.commit()?;
                return applied(EventOutcome::Applied);
            }
        };
        let mut counted = 0u64;
        for r in recipients {
            let r = fold_address(r);
            if !rec.recipients.contains(&r) || !rec.outcomes.insert(format!("{tag}:{r}")) {
                continue;
            }
            counted += 1;
            if let Some(reason) = reason {
                let key = suppression_key(&rec.mail_id, &r);
                let mut table = txn.open_table(MAIL_SUPPRESSION)?;
                if table.get(key.as_str())?.is_none() {
                    let s = Suppression {
                        address: r.clone(),
                        reason,
                        added_unix: now,
                        send_id: rec.send_id.clone(),
                    };
                    table.insert(key.as_str(), serde_json::to_vec(&s)?.as_slice())?;
                }
            }
        }
        let mut paused = None;
        if counted > 0 && reason.is_some() {
            let hard = reason == Some(SuppressionReason::HardBounce);
            Self::bump_day_in(&txn, &rec.mail_id, day_of(now), rec.stream, |s| {
                if hard {
                    s.hard_bounces += counted;
                } else {
                    s.complaints += counted;
                }
            })?;
            if Self::run_gate_in(&txn, &rec, now)? {
                paused = Some((rec.project_id.clone(), rec.stream));
            }
        }
        Self::put_send_in(&txn, &rec)?;
        txn.commit()?;
        Ok(EventApplied {
            outcome: EventOutcome::Applied,
            paused,
        })
    }

    /// The rolling 7-day counts of one (mail_id, stream).
    fn window_counts_in(
        daily: &impl ReadableTable<&'static str, &'static [u8]>,
        mail_id: &str,
        stream: Stream,
        now: u64,
    ) -> Result<GateCounts> {
        let today = day_of(now);
        let mut c = GateCounts::default();
        for day in today.saturating_sub(GATE_WINDOW_DAYS - 1)..=today {
            if let Some(v) = daily.get(day_key(mail_id, day).as_str())? {
                let d: MailDay = decode(v.value())?;
                let s: StreamDay = d.streams.get(&stream).copied().unwrap_or_default();
                c.sent += s.sent;
                c.hard_bounces += s.hard_bounces;
                c.complaints += s.complaints;
            }
        }
        Ok(c)
    }

    /// Pause the send's stream if its window crossed a threshold. Only the project the send
    /// belongs to, and only while it still holds the same `mail_id` (a re-created slug's new
    /// approval is never paused by the old one's events). Returns whether it paused just now.
    fn run_gate_in(txn: &redb::WriteTransaction, rec: &SendRecord, now: u64) -> Result<bool> {
        let c =
            Self::window_counts_in(&txn.open_table(MAIL_DAILY)?, &rec.mail_id, rec.stream, now)?;
        let cause = match policy::gate_verdict(c) {
            GateVerdict::Clean => return Ok(false),
            GateVerdict::Bounces => PauseCause::GateBounces,
            GateVerdict::Complaints => PauseCause::GateComplaints,
        };
        let o = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &rec.project_id,
        )?;
        let Some(mut o) = o.filter(|o| o.mail_id == rec.mail_id) else {
            return Ok(false);
        };
        if o.stream_paused.contains_key(&rec.stream) {
            return Ok(false);
        }
        let note = format!(
            "7-day: {} sent, {} hard bounces, {} complaints",
            c.sent, c.hard_bounces, c.complaints
        );
        o.stream_paused.insert(
            rec.stream,
            Pause {
                cause,
                at: now,
                note,
            },
        );
        o.warmup_start = now;
        txn.open_table(MAIL_OUTBOUND)?
            .insert(rec.project_id.as_str(), serde_json::to_vec(&o)?.as_slice())?;
        Ok(true)
    }

    /// The owner's view of a stream's window (`jkbase mail outbound status`).
    pub fn mail_window_counts(
        &self,
        mail_id: &str,
        stream: Stream,
        now: u64,
    ) -> Result<(GateCounts, u64)> {
        let txn = self.db.begin_read()?;
        let daily = txn.open_table(MAIL_DAILY)?;
        let c = Self::window_counts_in(&daily, mail_id, stream, now)?;
        let reserved = match daily.get(day_key(mail_id, day_of(now)).as_str())? {
            Some(v) => decode::<MailDay>(v.value())?.reserved,
            None => 0,
        };
        Ok((c, reserved))
    }

    // -- Suppression list --

    pub fn list_mail_suppressions(&self, project_id: &str) -> Result<Vec<Suppression>> {
        let Some(o) = self.get_mail_outbound(project_id)? else {
            return Ok(Vec::new());
        };
        let txn = self.db.begin_read()?;
        let lo = format!("{}:", o.mail_id);
        let hi = format!("{};", o.mail_id);
        let mut out = Vec::new();
        for entry in txn
            .open_table(MAIL_SUPPRESSION)?
            .range(lo.as_str()..hi.as_str())?
        {
            out.push(decode(entry?.1.value())?);
        }
        Ok(out)
    }

    /// The owner lifts one suppression (§4(k)). Returns whether it was there.
    pub fn remove_mail_suppression(&self, project_id: &str, address: &str) -> Result<bool> {
        let Some(o) = self.get_mail_outbound(project_id)? else {
            return Ok(false);
        };
        let txn = self.db.begin_write()?;
        let existed = txn
            .open_table(MAIL_SUPPRESSION)?
            .remove(suppression_key(&o.mail_id, &fold_address(address)).as_str())?
            .is_some();
        txn.commit()?;
        Ok(existed)
    }

    pub(super) fn drop_suppressions_in(txn: &redb::WriteTransaction, mail_id: &str) -> Result<()> {
        let lo = format!("{mail_id}:");
        let hi = format!("{mail_id};");
        let mut table = txn.open_table(MAIL_SUPPRESSION)?;
        let keys: Vec<String> = table
            .range(lo.as_str()..hi.as_str())?
            .filter_map(|e| e.ok())
            .map(|(k, _)| k.value().to_string())
            .collect();
        for k in keys {
            table.remove(k.as_str())?;
        }
        Ok(())
    }

    /// Retention sweep (§4(j)): sends past 30 days, day rows past the gate window, notification
    /// ids past their horizon, and suppressions of `mail_id`s no outbound row holds any more.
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
        txn.commit()?;
        Ok(removed)
    }
}
