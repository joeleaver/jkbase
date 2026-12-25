//! Managed mail (M4): who inbound mail is taken for, and the daily cap (docs/managed-mail-design.md
//! §4(b), §4(i)).
//!
//! One decision, [`GateTables::decide`], made three times, each in the transaction it informs:
//!
//! - [`Store::mail_inbound_rcpt`], at RCPT: a mail domain whose binding still holds, a project
//!   whose *live* deployment takes this local part, a project not blocked, room in its daily cap.
//!   Advisory for the cap: it only reads the count.
//! - [`Store::reserve_mail_inbound`], at the end of DATA, before `250`: every recipient decided
//!   again, and its place counted, in one write transaction. Parallel sessions serialize here, so
//!   the cap holds: none of them gets a `250` the count has no room for. A place a message never
//!   used (the spool failed) is given back ([`Store::release_mail_inbound`]).
//! - [`Store::record_mail_inbound_accepted`], the edge's report: each recipient's domain must still
//!   be the named project's; a reserved recipient consumes its place, an unreserved one is decided
//!   in full and needs room. So a report can't count, meter or log mail the server wouldn't take,
//!   and a compromised edge can't inflate a project's count past what it could have accepted.
//!
//! A domain is ours to take mail for only while its project holds mail approval (MB2,
//! [`super::mail_approval`]); without it the domain answers like one we don't host. Nothing is
//! cached: a domain removed or taken over, or a project's approval revoked, stops mail at once.

use super::mail_inbound::{
    INBOUND_RETENTION_SECS, InboundRecord, InboundState, MAX_INBOUND_RECIPIENTS, daily_key,
    index_key, row_key, split_recipient, valid_in_id,
};
use super::mail_sends::decode;
use super::*;
use crate::mail::policy::day_of;
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, AcceptedReport, InboundReserveResponse, MAX_INBOUND_MESSAGE_BYTES,
    RcptDefer, RcptReject, RcptResponse, valid_envelope_from,
};
use std::collections::BTreeMap;
use std::net::IpAddr;

/// A reservation the report never consumed nor the edge released (it died between the two) is
/// dropped after the inbound retry window, its place still counted: a lost place only lowers that
/// day's cap.
pub const RESERVATION_TTL_SECS: u64 = 4 * 86_400;

/// A place held in [`MAIL_INBOUND_DAILY`] for one recipient of a message not yet reported.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reservation {
    /// The day it counts against (a release after midnight gives back yesterday's place).
    pub day: u64,
    pub created_unix: u64,
}

/// The live `[mail.inbound]` of a project, or `None` when it takes no mail.
pub type LiveInbound<'a> = &'a dyn Fn(&str) -> Option<MailInboundConfig>;

/// What [`GateTables::decide`] found.
enum Decision {
    Take(MailDomain),
    Answer(RcptResponse),
}

/// The tables a decision reads, from either kind of transaction.
pub(super) struct GateTables<T> {
    mail_domains: T,
    domains: T,
    projects: T,
    status: T,
    quotas: T,
    approvals: T,
}

type Def = TableDefinition<'static, &'static str, &'static [u8]>;

impl<T: ReadableTable<&'static str, &'static [u8]>> GateTables<T> {
    pub(super) fn open<E: Into<anyhow::Error>>(open: impl Fn(Def) -> Result<T, E>) -> Result<Self> {
        let o = |d| open(d).map_err(Into::into);
        Ok(Self {
            mail_domains: o(MAIL_DOMAINS)?,
            domains: o(DOMAINS)?,
            projects: o(PROJECTS)?,
            status: o(QUOTA_STATUS)?,
            quotas: o(QUOTAS)?,
            approvals: o(MAIL_APPROVALS)?,
        })
    }

    /// The recipient's local part and mail domain, if the domain is ours, still bound, and its
    /// project mail-approved for the domain's tenant. Every decision goes through here, so no
    /// path admits mail for an unapproved project.
    ///
    /// For mailboxes, so the platform's own domain too; an app's mail asks [`Self::apps`].
    pub(super) fn bound(&self, recipient: &str) -> Result<Option<(String, MailDomain)>> {
        let Some((local, md)) = self.bound_domain(recipient)? else {
            return Ok(None);
        };
        if !Store::mail_approved_in(
            &self.approvals,
            &self.projects,
            &md.project_id,
            &md.tenant_id,
        )? {
            return Ok(None);
        }
        Ok(Some((local, md)))
    }

    /// Whether an app may have mail for `md`: never on the platform's own domain, whatever its
    /// `[mail.inbound]` says, a catch-all included.
    pub(super) fn apps(&self, md: &MailDomain) -> Result<bool> {
        app_bound_in(&self.domains, &self.projects, md)
    }

    /// [`Self::bound`] without the approval: only for a recipient already decided in full
    /// (reserved before `250`, approval included). A revoke after that `250` must not drop the
    /// message it admitted: it is recorded, and delivery holds it until approval is back.
    fn bound_domain(&self, recipient: &str) -> Result<Option<(String, MailDomain)>> {
        let Some((local, domain)) = split_recipient(recipient) else {
            return Ok(None);
        };
        let Some(v) = self.mail_domains.get(domain.as_str())? else {
            return Ok(None);
        };
        let md: MailDomain = decode(v.value())?;
        if md.status == MailDomainStatus::Unknown
            || !binding_valid_in(&self.domains, &self.projects, &md)?
        {
            return Ok(None);
        }
        Ok(Some((local, md)))
    }

    fn blocked(&self, project_id: &str) -> Result<bool> {
        Ok(match self.status.get(project_id)? {
            Some(v) => decode::<QuotaStatus>(v.value())?.bandwidth_blocked,
            None => false,
        })
    }

    fn quota(&self, project_id: &str) -> Result<QuotaLimits> {
        Ok(match self.quotas.get(project_id)? {
            Some(v) => decode(v.value())?,
            None => DEFAULT_QUOTA,
        })
    }

    /// Everything but the cap.
    fn decide(&self, recipient: &str, live: LiveInbound) -> Result<Decision> {
        let bound = match self.bound(recipient)? {
            Some((local, md)) if self.apps(&md)? => Some((local, md)),
            _ => None,
        };
        let Some((local, md)) = bound else {
            return Ok(Decision::Answer(match split_recipient(recipient) {
                None => reject(RcptReject::BadAddress),
                Some(_) => reject(RcptReject::UnknownDomain),
            }));
        };
        // Domain known: from here a refusal names the recipient, not the domain.
        match live(&md.project_id) {
            Some(cfg) if cfg.accepts(&local) => {}
            _ => return Ok(Decision::Answer(reject(RcptReject::UnknownRecipient))),
        }
        if self.blocked(&md.project_id)? {
            return Ok(Decision::Answer(defer(RcptDefer::Unavailable)));
        }
        Ok(Decision::Take(md))
    }
}

fn reject(reason: RcptReject) -> RcptResponse {
    RcptResponse::Reject { reason }
}

fn defer(reason: RcptDefer) -> RcptResponse {
    RcptResponse::Defer { reason }
}

pub(super) fn count_in(t: &impl ReadableTable<&'static str, &'static [u8]>, key: &str) -> Result<u64> {
    Ok(match t.get(key)? {
        Some(v) => decode(v.value())?,
        None => 0,
    })
}

fn reservation_prefix(in_id: &str) -> (String, String) {
    // `|` then `}`: the next byte, so the range is exactly this id's keys.
    (format!("{in_id}|"), format!("{in_id}}}"))
}

impl Store {
    /// The RCPT-time gate (P0-MAIL-3). `live` reads the project's live `[mail.inbound]` (from its
    /// deployed `_mail.json`).
    pub fn mail_inbound_rcpt(
        &self,
        recipient: &str,
        now: u64,
        live: LiveInbound,
    ) -> Result<RcptResponse> {
        let txn = self.db.begin_read()?;
        let t = GateTables::open(|d| txn.open_table(d))?;
        let md = match t.decide(recipient, live)? {
            Decision::Take(md) => md,
            Decision::Answer(a) => return Ok(a),
        };
        let quota = t.quota(&md.project_id)?;
        let daily = txn.open_table(MAIL_INBOUND_DAILY)?;
        if count_in(&daily, &daily_key(&md.project_id, day_of(now)))? >= quota.mail_received_per_day
        {
            return Ok(defer(RcptDefer::DailyCap));
        }
        Ok(RcptResponse::Accept {
            project_id: md.project_id,
            domain: md.domain,
            max_size: MAX_INBOUND_MESSAGE_BYTES,
            queued_bytes_max: quota.mail_queued_bytes_max,
            tenant: md.tenant_id,
        })
    }

    /// Recipients counted for `project_id` today (UTC): reported, and reserved but not yet.
    pub fn mail_received_today(&self, project_id: &str, now: u64) -> Result<u64> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(MAIL_INBOUND_DAILY)?;
        count_in(&t, &daily_key(project_id, day_of(now)))
    }

    /// Hold each recipient's place in its project's daily cap, before `250`: all of them or none.
    /// `Err` only for a malformed request (never one the edge makes).
    pub fn reserve_mail_inbound(
        &self,
        in_id: &str,
        recipients: &[AcceptedRecipient],
        now: u64,
        live: LiveInbound,
    ) -> Result<Option<InboundReserveResponse>> {
        if !valid_in_id(in_id)
            || recipients.is_empty()
            || recipients.len() > MAX_INBOUND_RECIPIENTS
            || recipients.iter().any(|a| a.mailbox.is_some())
        {
            return Ok(None);
        }
        let day = day_of(now);
        let txn = self.db.begin_write()?;
        {
            let t = GateTables::open(|d| txn.open_table(d))?;
            let rows = txn.open_table(MAIL_INBOUND)?;
            let mut held = txn.open_table(MAIL_INBOUND_RESERVED)?;
            let mut daily = txn.open_table(MAIL_INBOUND_DAILY)?;
            let mut fresh: BTreeMap<String, u64> = BTreeMap::new();
            let mut keys = Vec::new();
            for a in recipients {
                let md = match t.decide(&a.recipient, live)? {
                    Decision::Take(md) if md.project_id == a.project_id => md,
                    Decision::Answer(RcptResponse::Defer { reason }) => {
                        return Ok(Some(InboundReserveResponse::Defer { reason }));
                    }
                    // Taken at RCPT, not now: the sender retries and RCPT says why.
                    _ => {
                        return Ok(Some(InboundReserveResponse::Defer {
                            reason: RcptDefer::Unavailable,
                        }));
                    }
                };
                // `decide` took it, so it has a canonical form; one without is a malformed request.
                let Some(key) = row_key(in_id, &md.project_id, &a.recipient) else {
                    return Ok(None);
                };
                if rows.get(key.as_str())?.is_some()
                    || held.get(key.as_str())?.is_some()
                    || keys.contains(&key)
                {
                    continue; // a retried reserve, or the recipient twice
                }
                keys.push(key);
                *fresh.entry(md.project_id).or_insert(0) += 1;
            }
            for (project, n) in &fresh {
                let k = daily_key(project, day);
                let cur = count_in(&daily, &k)?;
                if cur.saturating_add(*n) > t.quota(project)?.mail_received_per_day {
                    return Ok(Some(InboundReserveResponse::Defer {
                        reason: RcptDefer::DailyCap,
                    }));
                }
                daily.insert(k.as_str(), serde_json::to_vec(&(cur + n))?.as_slice())?;
            }
            let r = serde_json::to_vec(&Reservation {
                day,
                created_unix: now,
            })?;
            for k in &keys {
                held.insert(k.as_str(), r.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(Some(InboundReserveResponse::Reserved))
    }

    /// Give back a message's unconsumed places (it was never spooled). Idempotent.
    pub fn release_mail_inbound(&self, in_id: &str) -> Result<usize> {
        if !valid_in_id(in_id) {
            return Ok(0);
        }
        let txn = self.db.begin_write()?;
        let n = {
            let mut held = txn.open_table(MAIL_INBOUND_RESERVED)?;
            let (lo, hi) = reservation_prefix(in_id);
            let found: Vec<(String, Reservation)> = held
                .range(lo.as_str()..hi.as_str())?
                .map(|e| {
                    let (k, v) = e?;
                    Ok((k.value().to_string(), decode(v.value())?))
                })
                .collect::<Result<_>>()?;
            let mut daily = txn.open_table(MAIL_INBOUND_DAILY)?;
            for (k, r) in &found {
                held.remove(k.as_str())?;
                // `{in_id}|{project}|{rcpt}`: project ids hold no `|`.
                let Some(project) = k.split('|').nth(1) else {
                    continue;
                };
                let dk = daily_key(project, r.day);
                let cur = count_in(&daily, &dk)?;
                daily.insert(
                    dk.as_str(),
                    serde_json::to_vec(&cur.saturating_sub(1))?.as_slice(),
                )?;
            }
            found.len()
        };
        txn.commit()?;
        Ok(n)
    }

    /// Record a spooled message: one `Queued` row per recipient, the daily count and metering, in
    /// one transaction. Idempotent per row, so a retried report counts nothing twice. `false` =
    /// the report is malformed, or names a recipient the server wouldn't take for that project
    /// now (never retried): nothing is written.
    pub fn record_mail_inbound_accepted(
        &self,
        r: &AcceptedReport,
        now: u64,
        live: LiveInbound,
    ) -> Result<bool> {
        let Ok(remote_ip) = r.remote_ip.parse::<IpAddr>() else {
            return Ok(false);
        };
        if !valid_in_id(&r.in_id)
            || r.recipients.is_empty()
            || r.recipients.len() > MAX_INBOUND_RECIPIENTS
            || r.recipients.iter().any(|a| a.mailbox.is_some())
            || r.size > MAX_INBOUND_MESSAGE_BYTES
            || !valid_envelope_from(&r.envelope_from)
        {
            return Ok(false);
        }
        let day = day_of(now);
        let txn = self.db.begin_write()?;
        {
            let t = GateTables::open(|d| txn.open_table(d))?;
            let mut rows = txn.open_table(MAIL_INBOUND)?;
            let mut index = txn.open_table(MAIL_INBOUND_BY_PROJECT)?;
            let mut held = txn.open_table(MAIL_INBOUND_RESERVED)?;
            let mut daily = txn.open_table(MAIL_INBOUND_DAILY)?;
            // Rows new to the ledger, and of those the ones no reservation counted yet.
            let mut fresh: BTreeMap<&str, u64> = BTreeMap::new();
            let mut uncounted: BTreeMap<&str, u64> = BTreeMap::new();
            for a in &r.recipients {
                let Some(key) = row_key(&r.in_id, &a.project_id, &a.recipient) else {
                    return Ok(false); // no canonical form: no such mailbox, a malformed report
                };
                if rows.get(key.as_str())?.is_some() {
                    continue;
                }
                if held.remove(key.as_str())?.is_some() {
                    // Decided in full when reserved; the domain must still be the project's (a
                    // domain that changed hands since takes nothing for the old owner). Approval
                    // was decided then too: a revoke since holds the copy at delivery instead.
                    match t.bound_domain(&a.recipient)? {
                        Some((_, md)) if md.project_id == a.project_id && t.apps(&md)? => {}
                        _ => return Ok(false),
                    }
                } else {
                    match t.decide(&a.recipient, live)? {
                        Decision::Take(md) if md.project_id == a.project_id => {}
                        _ => return Ok(false),
                    }
                    *uncounted.entry(a.project_id.as_str()).or_insert(0) += 1;
                }
                let rec = InboundRecord {
                    in_id: r.in_id.clone(),
                    project_id: a.project_id.clone(),
                    recipient: a.recipient.clone(),
                    envelope_from: r.envelope_from.clone(),
                    remote_ip: remote_ip.to_string(),
                    size: r.size,
                    created_unix: now,
                    state: InboundState::Queued,
                };
                rows.insert(key.as_str(), serde_json::to_vec(&rec)?.as_slice())?;
                index.insert(index_key(&a.project_id, now, &key).as_str(), key.as_bytes())?;
                *fresh.entry(a.project_id.as_str()).or_insert(0) += 1;
            }
            for (project, n) in &uncounted {
                let k = daily_key(project, day);
                let cur = count_in(&daily, &k)?;
                if cur.saturating_add(*n) > t.quota(project)?.mail_received_per_day {
                    return Ok(false);
                }
                daily.insert(k.as_str(), serde_json::to_vec(&(cur + n))?.as_slice())?;
            }
            drop((t, rows, index, held, daily));
            for (project, n) in &fresh {
                let hour = now - now % 3600;
                Self::add_mail_received_usage_in(
                    &txn,
                    project,
                    hour,
                    *n,
                    r.size.saturating_mul(*n),
                )?;
            }
        }
        txn.commit()?;
        Ok(true)
    }

    /// Reservations past [`RESERVATION_TTL_SECS`] (their places stay counted). Part of
    /// [`Store::gc_mail_inbound`].
    pub(super) fn gc_mail_inbound_reserved_in(
        txn: &redb::WriteTransaction,
        now: u64,
    ) -> Result<usize> {
        let cutoff = now.saturating_sub(RESERVATION_TTL_SECS);
        let mut held = txn.open_table(MAIL_INBOUND_RESERVED)?;
        let stale: Vec<String> = held
            .iter()?
            .filter_map(|e| e.ok())
            .filter(|(_, v)| {
                decode::<Reservation>(v.value()).map_or(true, |r| r.created_unix < cutoff)
            })
            .map(|(k, _)| k.value().to_string())
            .collect();
        for k in &stale {
            held.remove(k.as_str())?;
        }
        Ok(stale.len())
    }
}

/// Retention past a reservation's life: a ledger row outlives it by far.
const _: () = assert!(RESERVATION_TTL_SECS < INBOUND_RETENTION_SECS);
