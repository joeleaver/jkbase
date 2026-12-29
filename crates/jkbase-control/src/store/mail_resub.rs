//! Managed mail (M2b): the recipient-started re-subscribe and jkbase's confirmations (design
//! §4(l), D16).
//!
//! **Intake** ([`Store::queue_resub_request`]) is all the `/r/{project}` form causes, and the
//! edge answers the form before it is even asked (same page, same time). An address is queued
//! only if it has an unsubscribe in that project, isn't suppressed there, and isn't blocked from
//! confirmations; one entry per address, so a repeat keeps its place.
//!
//! **Serving** ([`Store::lease_confirmations`]) walks each project's queue, ordered by when each
//! entry is due (a repeat request inside the address's 30-day window is due when the window
//! ends, so it never holds back the requests behind it): eligibility is checked again, and at most
//! max(20, 1% of 30-day marketing reach) confirmations go out in any 24 hours. Nothing is served
//! while the project's marketing stream (or all outbound) is paused. A confirmation uses up the
//! address's window only when the provider accepted it.
//!
//! **Invisible to the tenant.** Confirmations have their own ledger ([`ConfirmSend`]) and
//! provider-id map, never `MAIL_SENDS`: no log line, no metering, no daily cap, no suppression,
//! no tenant event. Their bounces and complaints count only in the project's marketing gate
//! (in fields the owner's view leaves out), and block further confirmations to that address
//! (`mail_confirm`, with the link itself).

use super::mail_marketing::{
    CONFIRM_LEASE_SECS, CONFIRM_TOKEN_TTL_SECS, CONFIRM_WINDOW_SECS, MkState, hex_lower,
    random_bytes, sha256_hex,
};
use super::mail_sends::{ReportOutcome, decode, suppression_key};
use super::mail_unsub::{UnsubState, unsub_key};
use super::mail_waiting::first_refusal;
use super::*;
use crate::mail::policy::{self, day_of};
use jkbase_common::mail_edge::Stream;
use jkbase_common::mail_marketing::{CONFIRM_LOCAL, ConfirmItem, base32_encode};
use std::collections::BTreeSet;

/// Queue entries a lease pass looks at per project.
const LEASE_SCAN_PER_PROJECT: usize = 256;

/// One re-subscribe request waiting its turn. The queue is ordered by [`Self::not_before`], then
/// by arrival, so a request still inside its address's 30-day window sorts after every request
/// that is due now: it can never sit at the head and hold back the requests behind it (a tenant
/// submitting its recently confirmed unsubscribers would otherwise fill every lease scan).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueEntry {
    pub address: String,
    pub requested_at: u64,
    /// When it may be sent: the request's time, or the end of the address's 30-day window.
    #[serde(default)]
    pub not_before: u64,
    /// The confirmation currently out for it (until its lease expires).
    #[serde(default)]
    pub lease: Option<String>,
    /// When the provider first refused it, while that may pass (`mail_waiting.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_unix: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConfirmState {
    Leased {
        until: u64,
    },
    Submitted {
        provider_message_id: String,
        at: u64,
    },
    Failed {
        at: u64,
    },
}

/// One of jkbase's confirmations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmSend {
    pub conf_id: String,
    pub mail_id: String,
    pub project_id: String,
    pub address: String,
    pub queue_key: String,
    pub token_hash: String,
    pub created_unix: u64,
    #[serde(flatten)]
    pub state: ConfirmState,
    /// `kind` seen so far (each counts once).
    #[serde(default)]
    pub outcomes: BTreeSet<String>,
}

/// A confirmation link (stored by hash).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmToken {
    pub mail_id: String,
    pub project_id: String,
    pub address: String,
    pub conf_id: String,
    pub expires: u64,
    /// Live only once the provider accepted the mail that carries it.
    pub sent: bool,
    pub used: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmBlockReason {
    Complaint,
    HardBounce,
    #[serde(other)]
    Unknown,
}

/// No project may send this address a confirmation until `until` (`u64::MAX`: for good).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ConfirmBlock {
    pub until: u64,
    pub reason: ConfirmBlockReason,
}

/// What a lease needs that isn't in the store.
pub struct ConfirmCtx<'a> {
    pub now: u64,
    /// `m.{domain}`: confirmations come from `confirm@unsub.{suffix}`.
    pub mail_suffix: &'a str,
    /// `mail.{domain}`: the link's host.
    pub web_host: &'a str,
}

fn queue_key(mail_id: &str, not_before: u64, seq: u64) -> String {
    format!("{mail_id}:{not_before:020}:{seq:020}")
}

impl Store {
    fn conf_blocked_in(txn: &redb::WriteTransaction, folded: &str, now: u64) -> Result<bool> {
        Ok(match txn.open_table(MAIL_CONF_BLOCK)?.get(folded)? {
            Some(v) => decode::<ConfirmBlock>(v.value())?.until > now,
            None => false,
        })
    }

    /// Whether `st` (of `folded` in `mail_id`) may be sent a confirmation at all, ignoring the
    /// 30-day window: it has something to lift, isn't suppressed, isn't blocked.
    fn confirm_eligible_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        folded: &str,
        st: Option<&UnsubState>,
        now: u64,
    ) -> Result<bool> {
        if !st.is_some_and(|s| s.has_unsub()) {
            return Ok(false);
        }
        if txn
            .open_table(MAIL_SUPPRESSION)?
            .get(suppression_key(mail_id, folded).as_str())?
            .is_some()
        {
            return Ok(false);
        }
        Ok(!Self::conf_blocked_in(txn, folded, now)?)
    }

    /// The form's request. Never says what happened; malformed input is just ignored.
    pub fn queue_resub_request(&self, project_id: &str, address: &str, now: u64) -> Result<()> {
        // Typed into a form: surrounding blanks aren't part of the address.
        let Some(folded) = policy::outbound_address(address.trim()) else {
            return Ok(());
        };
        let txn = self.db.begin_write()?;
        let Some(o) = txn
            .open_table(MAIL_OUTBOUND)?
            .get(project_id)?
            .map(|v| decode::<MailOutbound>(v.value()))
            .transpose()?
        else {
            return Ok(());
        };
        let st = Self::get_unsub_in(&txn, &o.mail_id, &folded)?;
        if !Self::confirm_eligible_in(&txn, &o.mail_id, &folded, st.as_ref(), now)? {
            return Ok(());
        }
        let pending_key = unsub_key(&o.mail_id, &folded);
        if txn
            .open_table(MAIL_RESUB_PENDING)?
            .get(pending_key.as_str())?
            .is_some()
        {
            return Ok(());
        }
        let Some(mut mk) = Self::get_mk_in(&txn, &o.mail_id)? else {
            return Ok(());
        };
        let seq = mk.next_seq;
        mk.next_seq += 1;
        mk.queued += 1;
        let window_end = st
            .as_ref()
            .and_then(|s| s.last_confirm_at)
            .map_or(0, |t| t.saturating_add(CONFIRM_WINDOW_SECS));
        let not_before = now.max(window_end);
        let entry = QueueEntry {
            address: folded,
            requested_at: now,
            not_before,
            lease: None,
            refused_unix: None,
        };
        txn.open_table(MAIL_RESUB_QUEUE)?.insert(
            queue_key(&o.mail_id, not_before, seq).as_str(),
            serde_json::to_vec(&entry)?.as_slice(),
        )?;
        txn.open_table(MAIL_RESUB_PENDING)?
            .insert(pending_key.as_str(), seq.to_le_bytes().as_slice())?;
        Self::put_mk_in(&txn, &mk)?;
        txn.commit()?;
        Ok(())
    }

    fn drop_queue_entry_in(
        txn: &redb::WriteTransaction,
        mk: &mut MkState,
        key: &str,
        folded: &str,
    ) -> Result<()> {
        if txn.open_table(MAIL_RESUB_QUEUE)?.remove(key)?.is_some() {
            mk.queued = mk.queued.saturating_sub(1);
        }
        txn.open_table(MAIL_RESUB_PENDING)?
            .remove(unsub_key(&mk.mail_id, folded).as_str())?;
        Ok(())
    }

    /// The confirmations due now, at most `max`, leased to the edge for [`CONFIRM_LEASE_SECS`].
    ///
    /// Fair across projects: they are served least recently leased first, each first up to an
    /// equal share of `max`, and only then does the rest go to those with more due. The edge
    /// leases again at once while a lease comes back full, so mail_id order with no share would
    /// let one project with a large cap take every lease and starve the projects after it.
    pub fn lease_confirmations(
        &self,
        max: usize,
        ctx: &ConfirmCtx<'_>,
    ) -> Result<Vec<ConfirmItem>> {
        let txn = self.db.begin_write()?;
        let global: GlobalOutbound = match txn.open_table(MAIL_GLOBAL)?.get("outbound")? {
            Some(v) => decode(v.value())?,
            None => GlobalOutbound::default(),
        };
        if global.paused.is_some() {
            return Ok(Vec::new());
        }
        let mut projects: Vec<MkState> = txn
            .open_table(MAIL_MK_STATE)?
            .iter()?
            .filter_map(|e| e.ok())
            .filter_map(|(_, v)| serde_json::from_slice::<MkState>(v.value()).ok())
            .filter(|m| m.queued > 0)
            .collect();
        projects.sort_by(|a, b| (a.last_lease_at, &a.mail_id).cmp(&(b.last_lease_at, &b.mail_id)));
        let confirm_domain = platform_confirm_domain(ctx.mail_suffix);
        let share = max.div_ceil(projects.len().max(1)).max(1);
        let mut items: Vec<ConfirmItem> = Vec::new();
        let mut more = Vec::new();
        for (i, mk) in projects.iter_mut().enumerate() {
            if items.len() >= max {
                break;
            }
            let limit = (items.len() + share).min(max);
            if Self::lease_project_in(&txn, mk, limit, ctx, &confirm_domain, &mut items)? {
                more.push(i);
            }
        }
        for i in more {
            if items.len() >= max {
                break;
            }
            Self::lease_project_in(
                &txn,
                &mut projects[i],
                max,
                ctx,
                &confirm_domain,
                &mut items,
            )?;
        }
        txn.commit()?;
        Ok(items)
    }

    /// What the provider has for `mail_id`, if it takes its marketing mail now.
    fn marketing_taken_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
    ) -> Result<Option<MailProvisioned>> {
        let row = txn.open_table(MAIL_PROVISIONED)?;
        let row = row.get(mail_id)?;
        let row = row.map(|v| decode::<MailProvisioned>(v.value()));
        Ok(row.transpose()?.filter(|p| p.takes(Stream::Marketing)))
    }

    /// Lease `mk`'s due confirmations into `items` until it holds `limit`. `true` = stopped at
    /// `limit` with more of this project's possibly due.
    fn lease_project_in(
        txn: &redb::WriteTransaction,
        mk: &mut MkState,
        limit: usize,
        ctx: &ConfirmCtx<'_>,
        confirm_domain: &str,
        items: &mut Vec<ConfirmItem>,
    ) -> Result<bool> {
        let now = ctx.now;
        let o = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            &mk.project_id,
        )?;
        let Some(o) = o.filter(|o| {
            o.mail_id == mk.mail_id && o.approved() && o.pause_for(Stream::Marketing).is_none()
        }) else {
            return Ok(false);
        };
        let ready = Self::marketing_taken_in(txn, &mk.mail_id)?
            .is_some_and(|p| p.confirm_identity.as_deref() == Some(confirm_domain));
        if !ready {
            return Ok(false);
        }
        mk.prune(now);
        let used = (mk.conf_sent.len() + mk.leased.len()) as u64;
        let mut room = mk.cap().saturating_sub(used);
        let mut limited = false;
        let entries: Vec<(String, QueueEntry)> = {
            let q = txn.open_table(MAIL_RESUB_QUEUE)?;
            let lo = format!("{}:", mk.mail_id);
            let hi = format!("{};", mk.mail_id);
            let mut v = Vec::new();
            for e in q
                .range(lo.as_str()..hi.as_str())?
                .take(LEASE_SCAN_PER_PROJECT)
            {
                let (k, val) = e?;
                v.push((k.value().to_string(), decode(val.value())?));
            }
            v
        };
        let tenant = o.provider_tenant(Stream::Marketing);
        for (key, mut entry) in entries {
            if items.len() >= limit {
                limited = true;
                break;
            }
            // Sorted by when each is due: nothing after this one is due either.
            if room == 0 || entry.not_before > now {
                break;
            }
            if entry
                .lease
                .as_ref()
                .is_some_and(|c| mk.leased.contains_key(c))
            {
                continue;
            }
            // An expired lease is void before the entry is leased again: its link never goes
            // live, and a late report of it is refused, so one address has one live
            // confirmation at a time (the edge also never submits past its lease).
            if let Some(old) = entry.lease.take() {
                Self::void_confirm_in(txn, &old, now)?;
            }
            let st = Self::get_unsub_in(txn, &mk.mail_id, &entry.address)?;
            if !Self::confirm_eligible_in(txn, &mk.mail_id, &entry.address, st.as_ref(), now)? {
                Self::drop_queue_entry_in(txn, mk, &key, &entry.address)?;
                continue;
            }
            let st = st.expect("eligible implies a row");
            if st
                .last_confirm_at
                .is_some_and(|t| t.saturating_add(CONFIRM_WINDOW_SECS) > now)
            {
                // Can't happen (a window starts only when a confirmation is sent, which ends
                // the address's queue entry); waiting is still the safe answer.
                continue;
            }
            let conf_id = format!("cnf_{}", hex_lower(&random_bytes::<16>()));
            let token = base32_encode(&random_bytes::<16>());
            let token_hash = sha256_hex(token.as_bytes());
            txn.open_table(MAIL_CONFIRM_TOKENS)?.insert(
                token_hash.as_str(),
                serde_json::to_vec(&ConfirmToken {
                    mail_id: mk.mail_id.clone(),
                    project_id: mk.project_id.clone(),
                    address: entry.address.clone(),
                    conf_id: conf_id.clone(),
                    expires: now + CONFIRM_TOKEN_TTL_SECS,
                    sent: false,
                    used: false,
                })?
                .as_slice(),
            )?;
            let until = now + CONFIRM_LEASE_SECS;
            let conf = ConfirmSend {
                conf_id: conf_id.clone(),
                mail_id: mk.mail_id.clone(),
                project_id: mk.project_id.clone(),
                address: entry.address.clone(),
                queue_key: key.clone(),
                token_hash,
                created_unix: now,
                state: ConfirmState::Leased { until },
                outcomes: BTreeSet::new(),
            };
            txn.open_table(MAIL_CONFIRMS)?
                .insert(conf_id.as_str(), serde_json::to_vec(&conf)?.as_slice())?;
            entry.lease = Some(conf_id.clone());
            txn.open_table(MAIL_RESUB_QUEUE)?
                .insert(key.as_str(), serde_json::to_vec(&entry)?.as_slice())?;
            mk.leased.insert(conf_id.clone(), until);
            room -= 1;
            items.push(ConfirmItem {
                conf_id,
                to: entry.address,
                from: format!("{CONFIRM_LOCAL}@{confirm_domain}"),
                sender_domain: st.sender_domain.clone(),
                link: format!("https://{}/c/{token}", ctx.web_host),
                provider_tenant: tenant.clone(),
                configuration_set: tenant.clone(),
                lease_until: Some(until),
            });
            mk.last_lease_at = now;
        }
        Self::put_mk_in(txn, mk)?;
        Ok(limited)
    }

    pub(super) fn get_confirm_in(
        txn: &redb::WriteTransaction,
        conf_id: &str,
    ) -> Result<Option<ConfirmSend>> {
        match txn.open_table(MAIL_CONFIRMS)?.get(conf_id)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    /// A lease that ran out: [`ConfirmState::Failed`], its link removed.
    fn void_confirm_in(txn: &redb::WriteTransaction, conf_id: &str, now: u64) -> Result<()> {
        let Some(mut c) = Self::get_confirm_in(txn, conf_id)? else {
            return Ok(());
        };
        if !matches!(c.state, ConfirmState::Leased { .. }) {
            return Ok(());
        }
        c.state = ConfirmState::Failed { at: now };
        txn.open_table(MAIL_CONFIRM_TOKENS)?
            .remove(c.token_hash.as_str())?;
        Self::put_confirm_in(txn, &c)
    }

    pub(super) fn put_confirm_in(txn: &redb::WriteTransaction, c: &ConfirmSend) -> Result<()> {
        txn.open_table(MAIL_CONFIRMS)?
            .insert(c.conf_id.as_str(), serde_json::to_vec(c)?.as_slice())?;
        Ok(())
    }

    /// The provider accepted a confirmation: its link goes live, the address's 30-day window
    /// starts, the cap counts it, and it counts as sent in the marketing gate.
    pub fn confirm_submitted(
        &self,
        conf_id: &str,
        provider_message_id: &str,
        now: u64,
    ) -> Result<ReportOutcome> {
        if provider_message_id.is_empty() || provider_message_id.len() > 256 {
            return Ok(ReportOutcome::Rejected);
        }
        let txn = self.db.begin_write()?;
        let Some(mut c) = Self::get_confirm_in(&txn, conf_id)? else {
            return Ok(ReportOutcome::Rejected);
        };
        match &c.state {
            ConfirmState::Leased { .. } => {}
            ConfirmState::Submitted {
                provider_message_id: p,
                ..
            } if p == provider_message_id => {
                return Ok(ReportOutcome::AlreadyDone);
            }
            _ => return Ok(ReportOutcome::Rejected),
        }
        {
            let mut ids = txn.open_table(MAIL_CONF_PROVIDER_IDS)?;
            if ids.get(provider_message_id)?.is_some()
                || txn
                    .open_table(MAIL_PROVIDER_IDS)?
                    .get(provider_message_id)?
                    .is_some()
            {
                return Ok(ReportOutcome::Rejected);
            }
            ids.insert(provider_message_id, conf_id.as_bytes())?;
        }
        c.state = ConfirmState::Submitted {
            provider_message_id: provider_message_id.to_string(),
            at: now,
        };
        Self::put_confirm_in(&txn, &c)?;
        let mut tokens = txn.open_table(MAIL_CONFIRM_TOKENS)?;
        let tok: Option<ConfirmToken> = match tokens.get(c.token_hash.as_str())? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        if let Some(mut t) = tok {
            t.sent = true;
            tokens.insert(c.token_hash.as_str(), serde_json::to_vec(&t)?.as_slice())?;
        }
        drop(tokens);
        if let Some(mut st) = Self::get_unsub_in(&txn, &c.mail_id, &c.address)? {
            st.last_confirm_at = Some(now);
            Self::put_unsub_in(&txn, &c.mail_id, &st)?;
        }
        if let Some(mut mk) = Self::get_mk_in(&txn, &c.mail_id)? {
            mk.leased.remove(conf_id);
            mk.conf_sent.push(now);
            let ours = txn
                .open_table(MAIL_RESUB_QUEUE)?
                .get(c.queue_key.as_str())?
                .map(|v| decode::<QueueEntry>(v.value()))
                .transpose()?
                .is_some_and(|e| e.lease.as_deref() == Some(conf_id));
            if ours {
                Self::drop_queue_entry_in(&txn, &mut mk, &c.queue_key, &c.address)?;
            }
            Self::put_mk_in(&txn, &mk)?;
        }
        Self::bump_day_in(&txn, &c.mail_id, day_of(now), Stream::Marketing, |s| {
            s.conf_sent += 1
        })?;
        txn.commit()?;
        Ok(ReportOutcome::Applied)
    }

    /// The edge couldn't send a leased confirmation. Transient: the entry keeps its place and is
    /// served again; permanent: the request is dropped, unless a pause reached the provider while
    /// the confirmation was on its way, which looks the same to the edge, or the refusal may pass
    /// (`mail_waiting.rs`): then it is due again after as long as it has been refused already,
    /// 30 s to 5 min. Either way its link never goes live.
    pub fn confirm_failed(
        &self,
        conf_id: &str,
        permanent: bool,
        now: u64,
    ) -> Result<ReportOutcome> {
        let txn = self.db.begin_write()?;
        let Some(mut c) = Self::get_confirm_in(&txn, conf_id)? else {
            return Ok(ReportOutcome::Rejected);
        };
        match c.state {
            ConfirmState::Leased { .. } => {}
            ConfirmState::Failed { .. } => return Ok(ReportOutcome::AlreadyDone),
            ConfirmState::Submitted { .. } => return Ok(ReportOutcome::Rejected),
        }
        // Refused by a provider that takes the project's mail.
        let refused = Self::marketing_taken_in(&txn, &c.mail_id)?.filter(|_| permanent);
        c.state = ConfirmState::Failed { at: now };
        Self::put_confirm_in(&txn, &c)?;
        txn.open_table(MAIL_CONFIRM_TOKENS)?
            .remove(c.token_hash.as_str())?;
        if let Some(mut mk) = Self::get_mk_in(&txn, &c.mail_id)? {
            mk.leased.remove(conf_id);
            let entry: Option<QueueEntry> = txn
                .open_table(MAIL_RESUB_QUEUE)?
                .get(c.queue_key.as_str())?
                .map(|v| decode(v.value()))
                .transpose()?;
            if let Some(mut e) = entry.filter(|e| e.lease.as_deref() == Some(conf_id)) {
                e.lease = None;
                let mut queue = txn.open_table(MAIL_RESUB_QUEUE)?;
                match refused {
                    None => {
                        let e = serde_json::to_vec(&e)?;
                        queue.insert(c.queue_key.as_str(), e.as_slice())?;
                    }
                    Some(p) => {
                        let changed = p.changed.get(&Stream::Marketing).copied();
                        match first_refusal(changed, e.refused_unix, now) {
                            None => {
                                drop(queue);
                                Self::drop_queue_entry_in(&txn, &mut mk, &c.queue_key, &c.address)?;
                            }
                            Some(first) => {
                                e.refused_unix = Some(first);
                                e.not_before = now + now.saturating_sub(first).clamp(30, 300);
                                // The queue is by when each is due.
                                let seq = c.queue_key.rsplit(':').next();
                                let seq = seq.and_then(|s| s.parse().ok()).unwrap_or_default();
                                let key = queue_key(&c.mail_id, e.not_before, seq);
                                queue.remove(c.queue_key.as_str())?;
                                queue.insert(key.as_str(), serde_json::to_vec(&e)?.as_slice())?;
                            }
                        }
                    }
                }
            }
            Self::put_mk_in(&txn, &mk)?;
        }
        txn.commit()?;
        Ok(ReportOutcome::Applied)
    }
}
