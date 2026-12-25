//! Managed mail (M2): provider events, the suppression list and the reputation gate (design §4(e),
//! §4(f)).
//!
//! An event reaches a project only through the provider message id recorded at `submitted`
//! (P0-MAIL-9): that id names one recipient's copy, and an event counts only for them. So a forged
//! or confused event can't suppress, or count against, an address the project never mailed, and a
//! complaint, which SES pins on everyone the message went to at that domain, can't block a
//! recipient who didn't complain. The `personal` stream sends one message to several people and has
//! rules of its own (`mail_personal_events.rs`). Each
//! (kind, recipient) counts once per send, and the notification id is recorded in the same commit
//! that applies the event, so an SNS retry after a crash still lands and a replay changes nothing.

use super::mail_sends::{MailDay, StreamDay, day_key, decode, suppression_key};
use super::*;
use crate::mail::policy::{self, GATE_WINDOW_DAYS, GateCounts, GateVerdict, day_of};
use jkbase_common::mail_address::canonical_address;
use jkbase_common::mail_edge::{EventOutcome, ProviderEvent, ProviderEventKind, Stream};

/// How long an applied notification id is remembered: a day past the edge's freshness window
/// (`jkbase_mail::sns::MAX_AGE_SECS`, 28 days, so a replay the edge still accepts is recognised);
/// the per-send outcome set makes a later replay harmless anyway.
pub const SNS_SEEN_RETENTION_SECS: u64 = 29 * 86_400;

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

/// Who asks for a suppression to be lifted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiftBy {
    /// The project's owner: hard bounces only. A complaint is the recipient saying no, which the
    /// sender doesn't get to overrule.
    Owner,
    /// A platform admin: any suppression.
    Admin,
}

/// What asking to lift one suppression did.
#[derive(Debug)]
pub enum SuppressionLift {
    Lifted(Suppression),
    NotSuppressed,
    /// Still suppressed: only an admin may lift it.
    AdminOnly,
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
            // One of jkbase's re-subscribe confirmations? Those never reach a tenant surface.
            let conf_id = txn
                .open_table(MAIL_CONF_PROVIDER_IDS)?
                .get(ev.provider_message_id.as_str())?
                .map(|v| String::from_utf8_lossy(v.value()).into_owned());
            let Some(conf_id) = conf_id else {
                if !Self::notice_event_in(&txn, ev)? {
                    return applied(EventOutcome::Unknown);
                }
                txn.open_table(MAIL_SNS_SEEN)?
                    .insert(ev.notification_id.as_str(), now.to_le_bytes().as_slice())?;
                txn.commit()?;
                return applied(EventOutcome::Applied);
            };
            txn.open_table(MAIL_SNS_SEEN)?
                .insert(ev.notification_id.as_str(), now.to_le_bytes().as_slice())?;
            return Self::apply_confirm_event_in(txn, &conf_id, ev, now);
        };
        let Some(mut rec) = Self::get_send_in(&txn, &send_id)? else {
            return applied(EventOutcome::Unknown);
        };
        // The other copies may still be in the spool: the send's own state doesn't matter here.
        let sent_to = rec.recipients_of(&ev.provider_message_id);
        if sent_to.is_empty() {
            return applied(EventOutcome::Unknown);
        }
        txn.open_table(MAIL_SNS_SEEN)?
            .insert(ev.notification_id.as_str(), now.to_le_bytes().as_slice())?;
        if rec.stream == Stream::Personal {
            return Self::apply_personal_event_in(txn, rec, &sent_to, &ev.kind, now);
        }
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
            // The provider's spelling, canonicalised as the send's recipients were.
            let Some(r) = canonical_address(r) else {
                continue;
            };
            if !sent_to.contains(&r) || !rec.outcomes.insert(format!("{tag}:{r}")) {
                continue;
            }
            counted += 1;
            let kind = match tag {
                "delivery" => TenantEventKind::Delivered,
                "bounce" => TenantEventKind::Bounced,
                _ => TenantEventKind::Complained,
            };
            Self::push_tenant_event_in(
                &txn,
                &rec.mail_id,
                TenantMailEvent {
                    seq: 0,
                    at: now,
                    kind,
                    stream: rec.stream,
                    address: r.clone(),
                    send_id: Some(rec.send_id.clone()),
                    list: rec.list.clone(),
                    scopes: Vec::new(),
                    via: None,
                },
            )?;
            if let Some(reason) = reason {
                let key = suppression_key(&rec.mail_id, &r);
                let mut table = txn.open_table(MAIL_SUPPRESSION)?;
                let held = match table.get(key.as_str())? {
                    Some(v) => Some(decode::<Suppression>(v.value())?.reason),
                    None => None,
                };
                // A complaint replaces a bounce, never the reverse: the owner may lift a bounce,
                // so a complaint hidden behind an older one would be theirs to lift too.
                let replaces = match held {
                    None => true,
                    Some(h) => {
                        reason == SuppressionReason::Complaint && h != SuppressionReason::Complaint
                    }
                };
                if replaces {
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
            if Self::run_gate_in(&txn, &rec.mail_id, &rec.project_id, rec.stream, now)? {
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

    /// The rolling 7-day counts of one (mail_id, stream). `with_confirms` adds jkbase's
    /// re-subscribe confirmations (the gate counts them; the owner's view never shows them).
    fn window_counts_in(
        daily: &impl ReadableTable<&'static str, &'static [u8]>,
        mail_id: &str,
        stream: Stream,
        with_confirms: bool,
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
                if with_confirms {
                    c.sent += s.conf_sent;
                    c.hard_bounces += s.conf_hard_bounces;
                    c.complaints += s.conf_complaints;
                }
            }
        }
        Ok(c)
    }

    /// Pause `stream` of `project_id` if its window crossed a threshold. Only while the project
    /// still holds `mail_id` (a re-created slug's new approval is never paused by the old one's
    /// events). Returns whether it paused just now.
    ///
    /// The pause note gives the owner's own counts (never the confirmations'); if those alone are
    /// clean it says only that complaints on re-subscribe confirmations were included (§4(l)).
    pub(super) fn run_gate_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        project_id: &str,
        stream: Stream,
        now: u64,
    ) -> Result<bool> {
        let daily = txn.open_table(MAIL_DAILY)?;
        let c = Self::window_counts_in(&daily, mail_id, stream, true, now)?;
        let own = Self::window_counts_in(&daily, mail_id, stream, false, now)?;
        drop(daily);
        let cause = match policy::stream_verdict(stream, c) {
            GateVerdict::Clean => return Ok(false),
            GateVerdict::Bounces => PauseCause::GateBounces,
            GateVerdict::Complaints => PauseCause::GateComplaints,
        };
        let o = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            project_id,
        )?;
        let Some(mut o) = o.filter(|o| o.mail_id == mail_id) else {
            return Ok(false);
        };
        if o.stream_paused.contains_key(&stream) {
            return Ok(false);
        }
        let mut note = format!(
            "7-day: {} sent, {} hard bounces, {} complaints",
            own.sent, own.hard_bounces, own.complaints
        );
        if policy::stream_verdict(stream, own) == GateVerdict::Clean {
            note.push_str("; includes complaints on re-subscribe confirmations");
        }
        o.stream_paused.insert(
            stream,
            Pause {
                cause,
                at: now,
                note,
            },
        );
        o.restart_warmup(stream, now);
        txn.open_table(MAIL_OUTBOUND)?
            .insert(project_id, serde_json::to_vec(&o)?.as_slice())?;
        Ok(true)
    }

    /// The owner's view of a stream's window (`jkbase mail outbound status`), and what is reserved
    /// today against the cap it counts toward.
    pub fn mail_window_counts(
        &self,
        mail_id: &str,
        stream: Stream,
        now: u64,
    ) -> Result<(GateCounts, u64)> {
        let txn = self.db.begin_read()?;
        let daily = txn.open_table(MAIL_DAILY)?;
        let c = Self::window_counts_in(&daily, mail_id, stream, false, now)?;
        let reserved = match daily.get(day_key(mail_id, day_of(now)).as_str())? {
            Some(v) => *decode::<MailDay>(v.value())?.reserved_mut(stream),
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

    /// Lift one suppression (§4(k)): an owner's hard bounces, or any as an admin. The reason is
    /// read in the transaction that removes it, so a complaint landing meanwhile still holds.
    pub fn lift_mail_suppression(
        &self,
        project_id: &str,
        address: &str,
        by: LiftBy,
    ) -> Result<SuppressionLift> {
        let Some(o) = self.get_mail_outbound(project_id)? else {
            return Ok(SuppressionLift::NotSuppressed);
        };
        // Typed by a person: surrounding blanks aren't part of the address.
        let Some(address) = canonical_address(address.trim()) else {
            return Ok(SuppressionLift::NotSuppressed);
        };
        let key = suppression_key(&o.mail_id, &address);
        let txn = self.db.begin_write()?;
        let held = {
            let mut table = txn.open_table(MAIL_SUPPRESSION)?;
            let held: Option<Suppression> = match table.get(key.as_str())? {
                Some(v) => Some(decode(v.value())?),
                None => None,
            };
            let Some(held) = held else {
                return Ok(SuppressionLift::NotSuppressed);
            };
            // An allowlist: a reason this build doesn't know is an admin's call too.
            if by == LiftBy::Owner && held.reason != SuppressionReason::HardBounce {
                return Ok(SuppressionLift::AdminOnly);
            }
            table.remove(key.as_str())?;
            held
        };
        txn.commit()?;
        Ok(SuppressionLift::Lifted(held))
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
}
