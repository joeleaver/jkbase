//! Managed mail (M2): the outbound policy gate and send ledger (design §4(d), §4(f), §4(j)).
//!
//! [`Store::authorize_mail_send`] is the whole gate, in one write transaction so no check can be
//! raced by the write that would have failed it: key → owner re-bind → approval → pauses → stream
//! → From/Sender alignment (P0-MAIL-2) → recipients → suppression → size → caps → reservation.
//! The edge then reports what the provider did (`submitted` / `failed`, or `release` when it
//! couldn't spool), and every provider event is attributed to a project only through the
//! provider message id recorded at `submitted` (P0-MAIL-9) — see `mail_events.rs`.
//!
//! The ledger holds envelope metadata only (ids, envelope from/to, size, status, provider id,
//! times), kept 30 days (§4(j)). Counters and suppression are keyed by the outbound `mail_id`, so a
//! project re-created under the same slug inherits none of them.

use super::*;
use crate::mail::policy::{self, day_of};
use jkbase_common::mail_edge::{
    Authorization, AuthorizeRequest, AuthorizeResponse, CheckResponse, MAX_MESSAGE_BYTES,
    MAX_RECIPIENTS, Refusal, RefusalCode, Stream, fold_address,
};
use std::collections::{BTreeMap, BTreeSet};

/// How long a send record (envelope metadata) is kept (§4(j)).
pub const SEND_RETENTION_SECS: u64 = 30 * 86_400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SendState {
    /// Reserved against the caps; the edge is spooling or retrying it.
    Authorized,
    /// The provider accepted it.
    Submitted {
        provider_message_id: String,
        at: u64,
    },
    /// Never sent: refused by the provider, dropped by a pause re-check, or expired in the spool.
    Failed { reason: String, at: u64 },
    /// The edge couldn't spool it; the reservation was returned and nothing was sent.
    Released { at: u64 },
    #[serde(other)]
    Unknown,
}

/// One send, as the owner's log shows it. No subject, no body, no headers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendRecord {
    pub send_id: String,
    pub project_id: String,
    pub tenant_id: String,
    pub mail_id: String,
    pub key_id: String,
    pub stream: Stream,
    pub from: String,
    /// The `Sender` the gate allowed, if any; re-checked with `from` before every attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// Envelope recipients, case-folded and deduplicated.
    pub recipients: Vec<String>,
    pub size: u64,
    pub created_unix: u64,
    #[serde(flatten)]
    pub state: SendState,
    /// Per-recipient outcomes seen so far, `kind:address` (`delivery`, `bounce`, `complaint`):
    /// each (kind, recipient) is counted toward metering and the gate at most once, whatever the
    /// provider re-sends.
    #[serde(default)]
    pub outcomes: BTreeSet<String>,
}

impl SendRecord {
    fn reserved(&self) -> u64 {
        self.recipients.len() as u64
    }
}

/// One stream's counts for one UTC day (recipients).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamDay {
    pub sent: u64,
    pub hard_bounces: u64,
    pub complaints: u64,
}

/// One project's (by `mail_id`) day: what is reserved against the daily cap, and per-stream counts
/// for the reputation gate. Transactional and marketing share the cap (§4(f)).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MailDay {
    pub reserved: u64,
    #[serde(default)]
    pub streams: BTreeMap<Stream, StreamDay>,
}

/// Outcome of a `release` / `submitted` / `failed` report.
#[derive(Debug, PartialEq, Eq)]
pub enum ReportOutcome {
    Applied,
    /// Already in that state (a retried report).
    AlreadyDone,
    /// No such send, or it's in a state that report can't follow.
    Rejected,
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(v: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(v)?)
}

pub(super) fn day_key(mail_id: &str, day: u64) -> String {
    format!("{mail_id}:{day:010}")
}

pub(super) fn suppression_key(mail_id: &str, folded: &str) -> String {
    format!("{mail_id}:{folded}")
}

fn index_key(project_id: &str, created: u64, send_id: &str) -> String {
    format!("{project_id}:{created:020}:{send_id}")
}

fn refuse(code: RefusalCode, message: impl Into<String>) -> AuthorizeResponse {
    AuthorizeResponse::Refused(Refusal {
        code,
        message: message.into(),
    })
}

/// Inputs of the gate that aren't in the store.
pub struct AuthorizeCtx<'a> {
    pub now: u64,
    /// jkbase's own mail zone (`m.{domain}`): never a From domain.
    pub mail_suffix: &'a str,
    /// The in-memory per-minute burst limiter, asked last (so a refusal for any other reason
    /// spends no burst): `true` = room, and the message is counted.
    pub burst: &'a mut dyn FnMut(&str) -> bool,
}

impl Store {
    /// The policy gate (design §4(d) steps 1–5) and reservation, in one write transaction.
    pub fn authorize_mail_send(
        &self,
        req: &AuthorizeRequest,
        ctx: AuthorizeCtx<'_>,
    ) -> Result<AuthorizeResponse> {
        let now = ctx.now;
        let txn = self.db.begin_write()?;
        // 1. The key, re-bound to the project's current owner.
        let fp = auth::token_fingerprint(&req.key_secret);
        let key: Option<MailKey> = match txn.open_table(MAIL_KEYS)?.get(fp.as_str())? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        let Some(key) = key.filter(|k| k.verify_secret(&req.key_secret)) else {
            return Ok(refuse(
                RefusalCode::Unauthorized,
                "unknown or revoked mail key",
            ));
        };
        if !Self::project_owned_in(&txn, &key.project_id, &key.tenant_id)? {
            return Ok(refuse(
                RefusalCode::Unauthorized,
                "unknown or revoked mail key",
            ));
        }
        let project_id = key.project_id.as_str();
        // 2. Approval (D11).
        let outbound = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            project_id,
        )?;
        let Some(outbound) = outbound.filter(|o| o.approved() && o.tenant_id == key.tenant_id)
        else {
            return Ok(refuse(
                RefusalCode::NotApproved,
                "outbound mail is not approved for this project",
            ));
        };
        // 3. Pauses: global, project, stream.
        let global: GlobalOutbound = match txn.open_table(MAIL_GLOBAL)?.get("outbound")? {
            Some(v) => decode(v.value())?,
            None => GlobalOutbound::default(),
        };
        if global.paused.is_some() {
            return Ok(refuse(
                RefusalCode::Paused,
                "outbound mail is paused platform-wide",
            ));
        }
        if let Some(p) = outbound.pause_for(req.stream) {
            return Ok(refuse(RefusalCode::Paused, pause_message(req.stream, p)));
        }
        // 4. Only the transactional stream exists until M2b.
        if req.stream != Stream::Transactional {
            return Ok(refuse(
                RefusalCode::StreamUnavailable,
                "the marketing stream is not available yet",
            ));
        }
        // 5. From (and Sender) within a verified, still-bound mail domain whose provider identity
        //    exists (P0-MAIL-2). This check is the only barrier between projects' domains.
        let provisioned: Option<MailProvisioned> = match txn
            .open_table(MAIL_PROVISIONED)?
            .get(outbound.mail_id.as_str())?
        {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        let Some(provisioned) =
            provisioned.filter(|p| p.project_id == project_id && p.streams.contains(&req.stream))
        else {
            return Ok(refuse(
                RefusalCode::NotApproved,
                "outbound mail is approved but not ready yet; try again shortly",
            ));
        };
        let verified = Self::sendable_domains_in(&txn, project_id, &provisioned)?;
        let mut senders = vec![req.from.as_str()];
        senders.extend(req.sender.as_deref());
        for addr in senders {
            if !policy::plausible_address(addr)
                || policy::sending_domain(addr, &verified, ctx.mail_suffix).is_none()
            {
                return Ok(refuse(
                    RefusalCode::FromNotAllowed,
                    format!("'{addr}' is not on one of this project's verified mail domains"),
                ));
            }
        }
        // 6. Recipients: 1..=50, plausible, deduplicated, none suppressed.
        let mut recipients: Vec<String> = req.recipients.iter().map(|r| fold_address(r)).collect();
        recipients.sort();
        recipients.dedup();
        if recipients.is_empty() || recipients.len() > MAX_RECIPIENTS {
            return Ok(refuse(
                RefusalCode::BadRecipients,
                format!("a message needs 1 to {MAX_RECIPIENTS} recipients"),
            ));
        }
        if let Some(bad) = recipients.iter().find(|r| !policy::plausible_address(r)) {
            return Ok(refuse(
                RefusalCode::BadRecipients,
                format!("'{bad}' is not a valid address"),
            ));
        }
        {
            let suppression = txn.open_table(MAIL_SUPPRESSION)?;
            for r in &recipients {
                if let Some(v) = suppression.get(suppression_key(&outbound.mail_id, r).as_str())? {
                    let s: Suppression = decode(v.value())?;
                    return Ok(refuse(
                        RefusalCode::Suppressed,
                        format!(
                            "'{r}' is on this project's suppression list ({})",
                            s.reason.as_str()
                        ),
                    ));
                }
            }
        }
        // 7. Size (D9).
        if req.size == 0 || req.size > MAX_MESSAGE_BYTES {
            return Ok(refuse(
                RefusalCode::TooLarge,
                format!("a message must be 1 to {MAX_MESSAGE_BYTES} bytes"),
            ));
        }
        // 8. Caps. Mail bytes count toward bandwidth (§4(i)), so a project blocked for bandwidth
        // sends nothing; then the daily cap (recipients, warm-up), then the burst.
        if let Some(v) = txn.open_table(QUOTA_STATUS)?.get(project_id)?
            && decode::<QuotaStatus>(v.value())?.bandwidth_blocked
        {
            return Ok(refuse(
                RefusalCode::RateLimited,
                "the project's monthly bandwidth quota is used up".to_string(),
            ));
        }
        let quota: QuotaLimits = match txn.open_table(QUOTAS)?.get(project_id)? {
            Some(v) => decode(v.value())?,
            None => DEFAULT_QUOTA,
        };
        let cap = policy::effective_daily_cap(quota.mail_sent_per_day, outbound.warmup_start, now);
        let today = day_of(now);
        let dk = day_key(&outbound.mail_id, today);
        let mut day: MailDay = match txn.open_table(MAIL_DAILY)?.get(dk.as_str())? {
            Some(v) => decode(v.value())?,
            None => MailDay::default(),
        };
        let n = recipients.len() as u64;
        if day.reserved.saturating_add(n) > cap {
            return Ok(refuse(
                RefusalCode::RateLimited,
                format!(
                    "daily send cap reached ({} of {cap} recipients today, UTC)",
                    day.reserved
                ),
            ));
        }
        if !(ctx.burst)(&outbound.mail_id) {
            return Ok(refuse(
                RefusalCode::RateLimited,
                format!(
                    "more than {} messages in a minute",
                    policy::BURST_PER_MINUTE
                ),
            ));
        }
        // 9. Reserve.
        day.reserved += n;
        txn.open_table(MAIL_DAILY)?
            .insert(dk.as_str(), serde_json::to_vec(&day)?.as_slice())?;
        let rec = SendRecord {
            send_id: auth::generate_mail_send_id(),
            project_id: project_id.to_string(),
            tenant_id: key.tenant_id.clone(),
            mail_id: outbound.mail_id.clone(),
            key_id: key.key_id.clone(),
            stream: req.stream,
            from: fold_address(&req.from),
            sender: req.sender.as_deref().map(fold_address),
            recipients,
            size: req.size,
            created_unix: now,
            state: SendState::Authorized,
            outcomes: BTreeSet::new(),
        };
        Self::put_send_in(&txn, &rec)?;
        txn.open_table(MAIL_SENDS_BY_PROJECT)?.insert(
            index_key(project_id, now, &rec.send_id).as_str(),
            rec.send_id.as_bytes(),
        )?;
        txn.commit()?;
        let tenant = outbound.provider_tenant(req.stream);
        Ok(AuthorizeResponse::Authorized(Authorization {
            send_id: rec.send_id,
            project_id: project_id.to_string(),
            configuration_set: tenant.clone(),
            provider_tenant: tenant,
            queued_bytes_max: quota.mail_queued_bytes_max,
        }))
    }

    /// The mail domains `project_id` may send from now: verified, still bound, and registered
    /// with the provider (in `provisioned`).
    fn sendable_domains_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        provisioned: &MailProvisioned,
    ) -> Result<Vec<String>> {
        let index = txn.open_table(MAIL_DOMAINS_BY_PROJECT)?;
        let mail = txn.open_table(MAIL_DOMAINS)?;
        let domains = txn.open_table(DOMAINS)?;
        let projects = txn.open_table(PROJECTS)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for entry in index.range(lo.as_str()..hi.as_str())? {
            let (_k, v) = entry?;
            let domain = String::from_utf8_lossy(v.value()).into_owned();
            let Some(row) = mail.get(domain.as_str())? else {
                continue;
            };
            let md: MailDomain = decode(row.value())?;
            if md.project_id == project_id
                && md.status == MailDomainStatus::Verified
                && binding_valid_in(&domains, &projects, &md)?
                && provisioned
                    .identities
                    .get(&md.domain)
                    .is_some_and(|i| i.dom_id == md.dom_id)
            {
                out.push(md.domain);
            }
        }
        Ok(out)
    }

    pub(super) fn put_send_in(txn: &redb::WriteTransaction, rec: &SendRecord) -> Result<()> {
        txn.open_table(MAIL_SENDS)?
            .insert(rec.send_id.as_str(), serde_json::to_vec(rec)?.as_slice())?;
        Ok(())
    }

    pub(super) fn get_send_in(
        txn: &redb::WriteTransaction,
        send_id: &str,
    ) -> Result<Option<SendRecord>> {
        match txn.open_table(MAIL_SENDS)?.get(send_id)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    pub fn get_mail_send(&self, send_id: &str) -> Result<Option<SendRecord>> {
        let txn = self.db.begin_read()?;
        match txn.open_table(MAIL_SENDS)?.get(send_id)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    /// Give back an authorized send's reservation (the edge couldn't spool it).
    pub fn release_mail_send(&self, send_id: &str, now: u64) -> Result<ReportOutcome> {
        self.settle_unsent(send_id, SendState::Released { at: now })
    }

    /// The send will never go (refused by the provider, expired, or dropped at the pre-submit
    /// check). Its reservation is returned: the cap counts what reached the provider or may yet.
    pub fn fail_mail_send(&self, send_id: &str, reason: &str, now: u64) -> Result<ReportOutcome> {
        let reason: String = reason
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect();
        self.settle_unsent(send_id, SendState::Failed { reason, at: now })
    }

    fn settle_unsent(&self, send_id: &str, to: SendState) -> Result<ReportOutcome> {
        let txn = self.db.begin_write()?;
        let Some(mut rec) = Self::get_send_in(&txn, send_id)? else {
            return Ok(ReportOutcome::Rejected);
        };
        match (&rec.state, &to) {
            (SendState::Authorized, _) => {}
            (SendState::Released { .. }, SendState::Released { .. })
            | (SendState::Failed { .. }, SendState::Failed { .. }) => {
                return Ok(ReportOutcome::AlreadyDone);
            }
            _ => return Ok(ReportOutcome::Rejected),
        }
        let dk = day_key(&rec.mail_id, day_of(rec.created_unix));
        let mut daily = txn.open_table(MAIL_DAILY)?;
        let day: Option<MailDay> = match daily.get(dk.as_str())? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        if let Some(mut day) = day {
            day.reserved = day.reserved.saturating_sub(rec.reserved());
            daily.insert(dk.as_str(), serde_json::to_vec(&day)?.as_slice())?;
        }
        drop(daily);
        rec.state = to;
        Self::put_send_in(&txn, &rec)?;
        txn.commit()?;
        Ok(ReportOutcome::Applied)
    }

    /// The provider accepted the send: record its message id (the only way events find their
    /// project, P0-MAIL-9), count it toward the gate, and meter it — all in one commit.
    pub fn submitted_mail_send(
        &self,
        send_id: &str,
        provider_message_id: &str,
        now: u64,
    ) -> Result<ReportOutcome> {
        if provider_message_id.is_empty() || provider_message_id.len() > 256 {
            return Ok(ReportOutcome::Rejected);
        }
        let txn = self.db.begin_write()?;
        let Some(mut rec) = Self::get_send_in(&txn, send_id)? else {
            return Ok(ReportOutcome::Rejected);
        };
        match &rec.state {
            SendState::Authorized => {}
            SendState::Submitted {
                provider_message_id: id,
                ..
            } if id == provider_message_id => return Ok(ReportOutcome::AlreadyDone),
            _ => return Ok(ReportOutcome::Rejected),
        }
        {
            let mut ids = txn.open_table(MAIL_PROVIDER_IDS)?;
            // A provider id is unique; one already naming another send is a confused edge, not
            // something to overwrite (it would re-attribute that send's events).
            if ids.get(provider_message_id)?.is_some() {
                return Ok(ReportOutcome::Rejected);
            }
            ids.insert(provider_message_id, send_id.as_bytes())?;
        }
        let n = rec.reserved();
        Self::bump_day_in(&txn, &rec.mail_id, day_of(now), rec.stream, |s| s.sent += n)?;
        Self::add_mail_usage_in(
            &txn,
            &rec.project_id,
            now / 3600 * 3600,
            n,
            rec.size.saturating_mul(n),
        )?;
        rec.state = SendState::Submitted {
            provider_message_id: provider_message_id.to_string(),
            at: now,
        };
        Self::put_send_in(&txn, &rec)?;
        txn.commit()?;
        Ok(ReportOutcome::Applied)
    }

    pub(super) fn bump_day_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        day: u64,
        stream: Stream,
        f: impl FnOnce(&mut StreamDay),
    ) -> Result<()> {
        let dk = day_key(mail_id, day);
        let mut daily = txn.open_table(MAIL_DAILY)?;
        let mut d: MailDay = match daily.get(dk.as_str())? {
            Some(v) => decode(v.value())?,
            None => MailDay::default(),
        };
        f(d.streams.entry(stream).or_default());
        daily.insert(dk.as_str(), serde_json::to_vec(&d)?.as_slice())?;
        Ok(())
    }

    /// The worker's pre-submit question: may this spooled send go now? A pause holds it (it
    /// still expires at the edge's retry horizon); a send whose project or approval is gone, or
    /// that is already settled, is dropped.
    pub fn check_mail_send(&self, send_id: &str, mail_suffix: &str) -> Result<CheckResponse> {
        // A write transaction only to share the gate's readers; it is dropped, never committed.
        let txn = self.db.begin_write()?;
        let Some(rec) = Self::get_send_in(&txn, send_id)? else {
            return Ok(CheckResponse::Drop {
                reason: "unknown send".into(),
            });
        };
        if rec.state != SendState::Authorized {
            return Ok(CheckResponse::Drop {
                reason: "send already settled".into(),
            });
        }
        let o = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &rec.project_id,
        )?;
        let Some(o) =
            o.filter(|o| o.approved() && o.mail_id == rec.mail_id && o.tenant_id == rec.tenant_id)
        else {
            return Ok(CheckResponse::Drop {
                reason: "outbound no longer approved".into(),
            });
        };
        let global: GlobalOutbound = match txn.open_table(MAIL_GLOBAL)?.get("outbound")? {
            Some(v) => decode(v.value())?,
            None => GlobalOutbound::default(),
        };
        if global.paused.is_some() {
            return Ok(CheckResponse::Hold {
                reason: "paused platform-wide".into(),
            });
        }
        if let Some(p) = o.pause_for(rec.stream) {
            return Ok(CheckResponse::Hold {
                reason: pause_message(rec.stream, p),
            });
        }
        // A send can wait up to a day: re-ask what the gate asked about the sender. A From domain
        // the project lost (and someone else may now hold), or a revoked key, stops it here
        // (P0-MAIL-2), instead of trusting that the provider was already re-pointed.
        let key_live = txn
            .open_table(MAIL_KEYS_BY_PROJECT)?
            .get(format!("{}:{}", rec.project_id, rec.key_id).as_str())?
            .is_some();
        if !key_live {
            return Ok(CheckResponse::Drop {
                reason: "the mail key was revoked".into(),
            });
        }
        let provisioned: Option<MailProvisioned> = match txn
            .open_table(MAIL_PROVISIONED)?
            .get(rec.mail_id.as_str())?
        {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        let verified = match provisioned
            .filter(|p| p.project_id == rec.project_id && p.streams.contains(&rec.stream))
        {
            Some(p) => Self::sendable_domains_in(&txn, &rec.project_id, &p)?,
            None => Vec::new(),
        };
        let senders = std::iter::once(rec.from.as_str()).chain(rec.sender.as_deref());
        for addr in senders {
            if policy::sending_domain(addr, &verified, mail_suffix).is_none() {
                return Ok(CheckResponse::Drop {
                    reason: "the From domain is no longer this project's".into(),
                });
            }
        }
        Ok(CheckResponse::Proceed)
    }

    /// The owner's delivery log, newest first (envelope metadata only).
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
            if rec.project_id != project_id
                || (failed_only && !matches!(rec.state, SendState::Failed { .. }))
            {
                continue;
            }
            out.push(rec);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Drop every send of a project (teardown), with their provider-id entries.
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
        Ok(())
    }

    pub(super) fn drop_send_in(txn: &redb::WriteTransaction, send_id: &str) -> Result<()> {
        let removed: Option<SendRecord> = match txn.open_table(MAIL_SENDS)?.remove(send_id)? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        if let Some(SendRecord {
            state:
                SendState::Submitted {
                    provider_message_id,
                    ..
                },
            ..
        }) = removed
        {
            txn.open_table(MAIL_PROVIDER_IDS)?
                .remove(provider_message_id.as_str())?;
        }
        Ok(())
    }
}

pub(super) fn pause_message(stream: Stream, p: &Pause) -> String {
    match p.cause {
        PauseCause::Admin => "outbound mail is paused for this project by the operator".to_string(),
        PauseCause::GateBounces => format!(
            "the {} stream is paused: hard-bounce rate over 3%",
            stream.as_str()
        ),
        PauseCause::GateComplaints => format!(
            "the {} stream is paused: complaint rate over 0.08%",
            stream.as_str()
        ),
    }
}
