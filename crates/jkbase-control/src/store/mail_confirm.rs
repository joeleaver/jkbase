//! Managed mail (M2b): what a sent confirmation leads to — the recipient's link (view and
//! apply, design §4(l)) and the provider's events for it. The queue and the leases are in
//! `mail_resub`.
//!
//! A link lifts only the scopes the page offered, once; its bounces and complaints block further
//! confirmations to the address and count in the project's marketing gate, and nothing of it
//! reaches a tenant surface.

use super::mail_marketing::{CONFIRM_COMPLAINT_BLOCK_SECS, LISTS_SHOWN_SECS, sha256_hex, u64_le};
use super::mail_resub::{ConfirmBlock, ConfirmBlockReason, ConfirmToken};
use super::mail_sends::decode;
use super::mail_unsub::{UnsubState, scope_of_key};
use super::*;
use crate::mail::policy::day_of;
use jkbase_common::mail_address::canonical_address;
use jkbase_common::mail_edge::{EventOutcome, ProviderEvent, ProviderEventKind, Stream};
use jkbase_common::mail_marketing::{
    ConfirmApplied, ConfirmView, Scope, ScopeOption, plausible_confirm_token,
};

impl Store {
    /// A live confirmation link's token row (sent, unused, unexpired, project still there).
    fn confirm_token_in(
        txn: &impl ReadTxn,
        token: &str,
        now: u64,
    ) -> Result<Option<(String, ConfirmToken, UnsubState)>> {
        if !plausible_confirm_token(token) {
            return Ok(None);
        }
        let hash = sha256_hex(token.as_bytes());
        let t: ConfirmToken = match txn.read_table(MAIL_CONFIRM_TOKENS)?.get(hash.as_str())? {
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
        txn: &impl ReadTxn,
        mail_id: &str,
        st: &UnsubState,
        now: u64,
    ) -> Result<Vec<ScopeOption>> {
        let mut out: Vec<ScopeOption> = st
            .scopes
            .iter()
            .filter(|(_, r)| r.unsub)
            .filter_map(|(k, _)| scope_of_key(k))
            .map(|scope| ScopeOption {
                scope,
                exception: false,
            })
            .collect();
        if st.scopes.get("all").is_some_and(|r| r.unsub) {
            let from = now.saturating_sub(LISTS_SHOWN_SECS);
            let lo = format!("{mail_id}:");
            let hi = format!("{mail_id};");
            for e in txn
                .read_table(MAIL_MK_LISTS)?
                .range(lo.as_str()..hi.as_str())?
            {
                let (k, v) = e?;
                let list = k.value()[lo.len()..].to_string();
                let recent = u64_le(v.value()).is_some_and(|t| t >= from);
                let own = st
                    .scopes
                    .get(&format!("list:{list}"))
                    .is_some_and(|r| r.unsub);
                if recent && !own && st.blocks(&list) {
                    out.push(ScopeOption {
                        scope: Scope::List(list),
                        exception: true,
                    });
                }
            }
        }
        out.sort_by(|a, b| a.scope.cmp(&b.scope));
        Ok(out)
    }

    /// Whether a confirmation token names a stored link (read transaction; see
    /// `unsub_token_row_exists` for why).
    fn confirm_token_exists(&self, token: &str) -> Result<bool> {
        if !plausible_confirm_token(token) {
            return Ok(false);
        }
        let txn = self.db.begin_read()?;
        Ok(txn
            .open_table(MAIL_CONFIRM_TOKENS)?
            .get(sha256_hex(token.as_bytes()).as_str())?
            .is_some())
    }

    /// The GET page of a confirmation link. Changes nothing, so it reads on a read transaction
    /// (see `lookup_unsub_token`).
    pub fn confirm_view(&self, token: &str, now: u64) -> Result<ConfirmView> {
        let txn = self.db.begin_read()?;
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
        if !self.confirm_token_exists(token)? {
            return Ok(ConfirmApplied::Invalid);
        }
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
            return Ok(EventApplied {
                outcome: EventOutcome::Applied,
                paused: None,
            });
        };
        let (tag, recipients): (&str, &[String]) = match &ev.kind {
            ProviderEventKind::Bounce {
                permanent: true,
                recipients,
            } => ("bounce", recipients),
            ProviderEventKind::Complaint { recipients } => ("complaint", recipients),
            _ => {
                txn.commit()?;
                return Ok(EventApplied {
                    outcome: EventOutcome::Applied,
                    paused: None,
                });
            }
        };
        let ours = recipients
            .iter()
            .any(|r| canonical_address(r).is_some_and(|r| r == c.address));
        if !ours || !c.outcomes.insert(tag.to_string()) {
            txn.commit()?;
            return Ok(EventApplied {
                outcome: EventOutcome::Applied,
                paused: None,
            });
        }
        let block = if tag == "bounce" {
            ConfirmBlock {
                until: u64::MAX,
                reason: ConfirmBlockReason::HardBounce,
            }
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
        Ok(EventApplied {
            outcome: EventOutcome::Applied,
            paused,
        })
    }
}
