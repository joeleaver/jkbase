//! Managed mail (M2b): the recipient-started re-subscribe and jkbase's confirmations (design
//! §4(l), D16).
//!
//! **Intake** ([`Store::queue_resub_request`]) is all the `/r/{project}` form causes, and the
//! edge answers the form before it is even asked (same page, same time). An address is queued
//! only if it has an unsubscribe in that project, isn't suppressed there, and isn't blocked from
//! confirmations; one entry per address, so a repeat keeps its place.
//!
//! **Serving** ([`Store::lease_confirmations`]) walks each project's FIFO: eligibility is checked
//! again, an address inside its 30-day window waits (keeping its place), and at most
//! max(20, 1% of 30-day marketing reach) confirmations go out in any 24 hours. Nothing is served
//! while the project's marketing stream (or all outbound) is paused. A confirmation uses up the
//! address's window only when the provider accepted it.
//!
//! **Invisible to the tenant.** Confirmations have their own ledger ([`ConfirmSend`]) and
//! provider-id map, never `MAIL_SENDS`: no log line, no metering, no daily cap, no suppression,
//! no tenant event. Their bounces and complaints count only in the project's marketing gate
//! (in fields the owner's view leaves out), and block further confirmations to that address.

use super::mail_marketing::{
    CONFIRM_COMPLAINT_BLOCK_SECS, CONFIRM_LEASE_SECS, CONFIRM_TOKEN_TTL_SECS, CONFIRM_WINDOW_SECS,
    LISTS_SHOWN_SECS, MkState, hex_lower, random_bytes, sha256_hex, u64_le,
};
use super::mail_sends::{ReportOutcome, decode, suppression_key};
use super::mail_unsub::{UnsubState, scope_of_key, unsub_key};
use super::*;
use crate::mail::policy::{self, day_of};
use jkbase_common::mail_edge::{
    EventOutcome, ProviderEvent, ProviderEventKind, Stream, fold_address,
};
use jkbase_common::mail_marketing::{
    CONFIRM_LOCAL, ConfirmApplied, ConfirmItem, ConfirmView, Scope, ScopeOption, base32_encode,
    plausible_confirm_token,
};
use std::collections::BTreeSet;

/// Queue entries a lease pass looks at per project.
const LEASE_SCAN_PER_PROJECT: usize = 256;

/// One re-subscribe request waiting its turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueEntry {
    pub address: String,
    pub requested_at: u64,
    /// The confirmation currently out for it (until its lease expires).
    #[serde(default)]
    pub lease: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConfirmState {
    Leased { until: u64 },
    Submitted { provider_message_id: String, at: u64 },
    Failed { at: u64 },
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

fn queue_key(mail_id: &str, seq: u64) -> String {
    format!("{mail_id}:{seq:020}")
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
        let folded = fold_address(address);
        if !policy::plausible_address(&folded) {
            return Ok(());
        }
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
        let entry = QueueEntry {
            address: folded,
            requested_at: now,
            lease: None,
        };
        txn.open_table(MAIL_RESUB_QUEUE)?.insert(
            queue_key(&o.mail_id, seq).as_str(),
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
    pub fn lease_confirmations(&self, max: usize, ctx: &ConfirmCtx<'_>) -> Result<Vec<ConfirmItem>> {
        let now = ctx.now;
        let txn = self.db.begin_write()?;
        let global: GlobalOutbound = match txn.open_table(MAIL_GLOBAL)?.get("outbound")? {
            Some(v) => decode(v.value())?,
            None => GlobalOutbound::default(),
        };
        if global.paused.is_some() {
            return Ok(Vec::new());
        }
        let projects: Vec<MkState> = txn
            .open_table(MAIL_MK_STATE)?
            .iter()?
            .filter_map(|e| e.ok())
            .filter_map(|(_, v)| serde_json::from_slice::<MkState>(v.value()).ok())
            .filter(|m| m.queued > 0)
            .collect();
        let confirm_domain = platform_confirm_domain(ctx.mail_suffix);
        let mut items = Vec::new();
        for mut mk in projects {
            if items.len() >= max {
                break;
            }
            let o = Self::outbound_bound_in(
                &txn.open_table(MAIL_OUTBOUND)?,
                &txn.open_table(PROJECTS)?,
                &mk.project_id,
            )?;
            let Some(o) = o.filter(|o| {
                o.mail_id == mk.mail_id && o.approved() && o.pause_for(Stream::Marketing).is_none()
            }) else {
                continue;
            };
            let ready = txn
                .open_table(MAIL_PROVISIONED)?
                .get(mk.mail_id.as_str())?
                .map(|v| decode::<MailProvisioned>(v.value()))
                .transpose()?
                .is_some_and(|p| {
                    p.streams.contains(&Stream::Marketing)
                        && p.confirm_identity.as_deref() == Some(confirm_domain.as_str())
                });
            if !ready {
                continue;
            }
            mk.prune(now);
            let used = (mk.conf_sent.len() + mk.leased.len()) as u64;
            let mut room = mk.cap().saturating_sub(used);
            let entries: Vec<(String, QueueEntry)> = {
                let q = txn.open_table(MAIL_RESUB_QUEUE)?;
                let lo = format!("{}:", mk.mail_id);
                let hi = format!("{};", mk.mail_id);
                let mut v = Vec::new();
                for e in q.range(lo.as_str()..hi.as_str())?.take(LEASE_SCAN_PER_PROJECT) {
                    let (k, val) = e?;
                    v.push((k.value().to_string(), decode(val.value())?));
                }
                v
            };
            let tenant = o.provider_tenant(Stream::Marketing);
            for (key, mut entry) in entries {
                if room == 0 || items.len() >= max {
                    break;
                }
                if entry.lease.as_ref().is_some_and(|c| mk.leased.contains_key(c)) {
                    continue;
                }
                let st = Self::get_unsub_in(&txn, &mk.mail_id, &entry.address)?;
                if !Self::confirm_eligible_in(&txn, &mk.mail_id, &entry.address, st.as_ref(), now)? {
                    Self::drop_queue_entry_in(&txn, &mut mk, &key, &entry.address)?;
                    continue;
                }
                let st = st.expect("eligible implies a row");
                if st
                    .last_confirm_at
                    .is_some_and(|t| t.saturating_add(CONFIRM_WINDOW_SECS) > now)
                {
                    continue; // inside the address's window: waits, keeping its place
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
                });
            }
            Self::put_mk_in(&txn, &mk)?;
        }
        txn.commit()?;
        Ok(items)
    }

    fn get_confirm_in(txn: &redb::WriteTransaction, conf_id: &str) -> Result<Option<ConfirmSend>> {
        match txn.open_table(MAIL_CONFIRMS)?.get(conf_id)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    fn put_confirm_in(txn: &redb::WriteTransaction, c: &ConfirmSend) -> Result<()> {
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
            ConfirmState::Submitted { provider_message_id: p, .. } if p == provider_message_id => {
                return Ok(ReportOutcome::AlreadyDone);
            }
            _ => return Ok(ReportOutcome::Rejected),
        }
        {
            let mut ids = txn.open_table(MAIL_CONF_PROVIDER_IDS)?;
            if ids.get(provider_message_id)?.is_some()
                || txn.open_table(MAIL_PROVIDER_IDS)?.get(provider_message_id)?.is_some()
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
    /// served again; permanent: the request is dropped. Either way its link never goes live.
    pub fn confirm_failed(&self, conf_id: &str, permanent: bool, now: u64) -> Result<ReportOutcome> {
        let txn = self.db.begin_write()?;
        let Some(mut c) = Self::get_confirm_in(&txn, conf_id)? else {
            return Ok(ReportOutcome::Rejected);
        };
        match c.state {
            ConfirmState::Leased { .. } => {}
            ConfirmState::Failed { .. } => return Ok(ReportOutcome::AlreadyDone),
            ConfirmState::Submitted { .. } => return Ok(ReportOutcome::Rejected),
        }
        c.state = ConfirmState::Failed { at: now };
        Self::put_confirm_in(&txn, &c)?;
        txn.open_table(MAIL_CONFIRM_TOKENS)?.remove(c.token_hash.as_str())?;
        if let Some(mut mk) = Self::get_mk_in(&txn, &c.mail_id)? {
            mk.leased.remove(conf_id);
            let entry: Option<QueueEntry> = txn
                .open_table(MAIL_RESUB_QUEUE)?
                .get(c.queue_key.as_str())?
                .map(|v| decode(v.value()))
                .transpose()?;
            if let Some(mut e) = entry.filter(|e| e.lease.as_deref() == Some(conf_id)) {
                if permanent {
                    Self::drop_queue_entry_in(&txn, &mut mk, &c.queue_key, &c.address)?;
                } else {
                    e.lease = None;
                    txn.open_table(MAIL_RESUB_QUEUE)?
                        .insert(c.queue_key.as_str(), serde_json::to_vec(&e)?.as_slice())?;
                }
            }
            Self::put_mk_in(&txn, &mk)?;
        }
        txn.commit()?;
        Ok(ReportOutcome::Applied)
    }

    /// A live confirmation link's token row (sent, unused, unexpired, project still there).
    fn confirm_token_in(
        txn: &redb::WriteTransaction,
        token: &str,
        now: u64,
    ) -> Result<Option<(String, ConfirmToken, UnsubState)>> {
        if !plausible_confirm_token(token) {
            return Ok(None);
        }
        let hash = sha256_hex(token.as_bytes());
        let t: ConfirmToken = match txn.open_table(MAIL_CONFIRM_TOKENS)?.get(hash.as_str())? {
            Some(v) => decode(v.value())?,
            None => return Ok(None),
        };
        if !t.sent || t.used || t.expires <= now || Self::get_mk_in(txn, &t.mail_id)?.is_none() {
            return Ok(None);
        }
        let Some(st) = Self::get_unsub_in(txn, &t.mail_id, &t.address)? else {
            return Ok(None);
        };
        Ok(Some((hash, t, st)))
    }

    /// The boxes the confirmation page offers: each unsubscribed scope, and under "all" each
    /// list sent on in the last 90 days that "all" blocks.
    fn confirm_options_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        st: &UnsubState,
        now: u64,
    ) -> Result<Vec<ScopeOption>> {
        let mut out: Vec<ScopeOption> = st
            .scopes
            .iter()
            .filter(|(_, r)| r.unsub)
            .filter_map(|(k, _)| scope_of_key(k))
            .map(|scope| ScopeOption { scope, exception: false })
            .collect();
        if st.scopes.get("all").is_some_and(|r| r.unsub) {
            let from = now.saturating_sub(LISTS_SHOWN_SECS);
            let lo = format!("{mail_id}:");
            let hi = format!("{mail_id};");
            for e in txn.open_table(MAIL_MK_LISTS)?.range(lo.as_str()..hi.as_str())? {
                let (k, v) = e?;
                let list = k.value()[lo.len()..].to_string();
                let recent = u64_le(v.value()).is_some_and(|t| t >= from);
                let own = st.scopes.get(&format!("list:{list}")).is_some_and(|r| r.unsub);
                if recent && !own && st.blocks(&list) {
                    out.push(ScopeOption { scope: Scope::List(list), exception: true });
                }
            }
        }
        out.sort_by(|a, b| a.scope.cmp(&b.scope));
        Ok(out)
    }

    /// The GET page of a confirmation link. Changes nothing.
    pub fn confirm_view(&self, token: &str, now: u64) -> Result<ConfirmView> {
        let txn = self.db.begin_write()?;
        let Some((_, t, st)) = Self::confirm_token_in(&txn, token, now)? else {
            return Ok(ConfirmView::Invalid);
        };
        let options = Self::confirm_options_in(&txn, &t.mail_id, &st, now)?;
        Ok(ConfirmView::Valid {
            sender_domain: st.sender_domain,
            options,
        })
    }

    /// Lift the ticked scopes (only those the page offered) and spend the link.
    pub fn confirm_apply(&self, token: &str, lift: &[Scope], now: u64) -> Result<ConfirmApplied> {
        let txn = self.db.begin_write()?;
        let Some((hash, mut t, mut st)) = Self::confirm_token_in(&txn, token, now)? else {
            return Ok(ConfirmApplied::Invalid);
        };
        let offered = Self::confirm_options_in(&txn, &t.mail_id, &st, now)?;
        let mut lifted = Vec::new();
        for o in &offered {
            if !lift.contains(&o.scope) || lifted.contains(&o.scope) {
                continue;
            }
            let key = match &o.scope {
                Scope::All => "all".to_string(),
                Scope::List(l) => format!("list:{l}"),
            };
            st.record(key, false, now);
            lifted.push(o.scope.clone());
        }
        t.used = true;
        txn.open_table(MAIL_CONFIRM_TOKENS)?
            .insert(hash.as_str(), serde_json::to_vec(&t)?.as_slice())?;
        Self::put_unsub_in(&txn, &t.mail_id, &st)?;
        if !lifted.is_empty() {
            Self::push_tenant_event_in(
                &txn,
                &t.mail_id,
                TenantMailEvent::unsubscribe(
                    TenantEventKind::Resubscribed,
                    &t.address,
                    lifted.clone(),
                    None,
                    now,
                ),
            )?;
        }
        txn.commit()?;
        Ok(ConfirmApplied::Applied { lifted })
    }

    /// A provider event for one of jkbase's confirmations (called from `apply_mail_event` with the
    /// notification already marked seen in `txn`). Counts only in the project's marketing gate,
    /// blocks confirmations to the address, and reaches no tenant surface. Commits `txn`.
    pub(super) fn apply_confirm_event_in(
        txn: redb::WriteTransaction,
        conf_id: &str,
        ev: &ProviderEvent,
        now: u64,
    ) -> Result<EventApplied> {
        let Some(mut c) = Self::get_confirm_in(&txn, conf_id)? else {
            txn.commit()?;
            return Ok(EventApplied { outcome: EventOutcome::Applied, paused: None });
        };
        let (tag, recipients): (&str, &[String]) = match &ev.kind {
            ProviderEventKind::Bounce { permanent: true, recipients } => ("bounce", recipients),
            ProviderEventKind::Complaint { recipients } => ("complaint", recipients),
            _ => {
                txn.commit()?;
                return Ok(EventApplied { outcome: EventOutcome::Applied, paused: None });
            }
        };
        let ours = recipients.iter().any(|r| fold_address(r) == c.address);
        if !ours || !c.outcomes.insert(tag.to_string()) {
            txn.commit()?;
            return Ok(EventApplied { outcome: EventOutcome::Applied, paused: None });
        }
        let block = if tag == "bounce" {
            ConfirmBlock { until: u64::MAX, reason: ConfirmBlockReason::HardBounce }
        } else {
            ConfirmBlock {
                until: now + CONFIRM_COMPLAINT_BLOCK_SECS,
                reason: ConfirmBlockReason::Complaint,
            }
        };
        {
            let mut blocks = txn.open_table(MAIL_CONF_BLOCK)?;
            let existing: Option<ConfirmBlock> = match blocks.get(c.address.as_str())? {
                Some(v) => Some(decode(v.value())?),
                None => None,
            };
            if existing.is_none_or(|e| e.until < block.until) {
                blocks.insert(c.address.as_str(), serde_json::to_vec(&block)?.as_slice())?;
            }
        }
        let hard = tag == "bounce";
        Self::bump_day_in(&txn, &c.mail_id, day_of(now), Stream::Marketing, |s| {
            if hard {
                s.conf_hard_bounces += 1;
            } else {
                s.conf_complaints += 1;
            }
        })?;
        if !hard && let Some(mut mk) = Self::get_mk_in(&txn, &c.mail_id)? {
            mk.conf_complaints.push(now);
            Self::put_mk_in(&txn, &mk)?;
        }
        Self::put_confirm_in(&txn, &c)?;
        let paused = Self::run_gate_in(&txn, &c.mail_id, &c.project_id, Stream::Marketing, now)?
            .then(|| (c.project_id.clone(), Stream::Marketing));
        txn.commit()?;
        Ok(EventApplied { outcome: EventOutcome::Applied, paused })
    }
}
