//! Managed mail (M2b): the project's event outbox, keyed by `mail_id` (a re-created slug sees
//! none of its predecessor's) (design §4(e), §4(l)) — what its
//! `[mail.events]` route will be sent, and what `GET /projects/{id}/mail/events` lists until then.
//! Per stream: deliveries, hard bounces and complaints of its own sends, and the unsubscribe
//! lifecycle of its marketing recipients.
//!
//! **Never anything about jkbase's re-subscribe confirmations** (§4(l)): those are attributed
//! through their own ledger and never call [`Store::push_tenant_event_in`]. A `resubscribed`
//! event is the one trace of a confirmation, and only once the recipient has ticked a box.

use super::mail_marketing::keys_with_prefix;
use super::mail_sends::decode;
use super::*;
use jkbase_common::mail_edge::Stream;
use jkbase_common::mail_marketing::{Scope, UnsubVia};

/// Events kept per project, and for how long.
pub const TENANT_EVENTS_MAX: u64 = 10_000;
pub const TENANT_EVENTS_RETENTION_SECS: u64 = 30 * 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TenantEventKind {
    Delivered,
    Bounced,
    Complained,
    Unsubscribed,
    /// The recipient used the Undo on the page within 10 minutes.
    UnsubscribeUndone,
    Resubscribed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantMailEvent {
    /// Per-project, increasing: a consumer resumes `after` the last one it saw.
    #[serde(default)]
    pub seq: u64,
    pub at: u64,
    pub kind: TenantEventKind,
    pub stream: Stream,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<Scope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<UnsubVia>,
}

impl TenantMailEvent {
    pub(super) fn unsubscribe(
        kind: TenantEventKind,
        address: &str,
        scopes: Vec<Scope>,
        via: Option<UnsubVia>,
        now: u64,
    ) -> Self {
        TenantMailEvent {
            seq: 0,
            at: now,
            kind,
            stream: Stream::Marketing,
            address: address.to_string(),
            send_id: None,
            list: None,
            scopes,
            via,
        }
    }
}

fn event_key(mail_id: &str, seq: u64) -> String {
    format!("{mail_id}:{seq:020}")
}

impl Store {
    /// Append one event, dropping the oldest past [`TENANT_EVENTS_MAX`].
    pub(super) fn push_tenant_event_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        mut ev: TenantMailEvent,
    ) -> Result<()> {
        let mut t = txn.open_table(MAIL_TENANT_EVENTS)?;
        let lo = format!("{mail_id}:");
        let hi = format!("{mail_id};");
        // The cursor only moves forward: the counter outlives the retention sweep (the newest
        // row covers rows written before the counter existed).
        let mut seqs = txn.open_table(MAIL_TENANT_EVENT_SEQ)?;
        let counted = match seqs.get(mail_id)? {
            Some(v) => u64::from_le_bytes(
                v.value()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("bad event seq"))?,
            ),
            None => 0,
        };
        let newest = match t.range(lo.as_str()..hi.as_str())?.next_back() {
            Some(e) => decode::<TenantMailEvent>(e?.1.value())?.seq,
            None => 0,
        };
        ev.seq = counted.max(newest) + 1;
        seqs.insert(mail_id, ev.seq.to_le_bytes().as_slice())?;
        t.insert(
            event_key(mail_id, ev.seq).as_str(),
            serde_json::to_vec(&ev)?.as_slice(),
        )?;
        if ev.seq > TENANT_EVENTS_MAX {
            let first: Option<String> = t
                .range(lo.as_str()..hi.as_str())?
                .next()
                .and_then(|e| e.ok())
                .map(|(k, _)| k.value().to_string());
            if let Some(k) = first
                && k.rsplit(':')
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .is_some_and(|s| s + TENANT_EVENTS_MAX <= ev.seq)
            {
                t.remove(k.as_str())?;
            }
        }
        Ok(())
    }

    /// The events of `mail_id` (the owner's outbound row's) after `after`, oldest first.
    pub fn list_tenant_mail_events(
        &self,
        mail_id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<TenantMailEvent>> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(MAIL_TENANT_EVENTS)?;
        let lo = event_key(mail_id, after.saturating_add(1));
        let hi = format!("{mail_id};");
        let mut out = Vec::new();
        for e in t.range(lo.as_str()..hi.as_str())? {
            out.push(decode(e?.1.value())?);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Events older than the retention window, per project (oldest first, stopping at the first
    /// young one).
    pub(super) fn gc_tenant_events_in(txn: &redb::WriteTransaction, now: u64) -> Result<usize> {
        let cutoff = now.saturating_sub(TENANT_EVENTS_RETENTION_SECS);
        let projects: Vec<String> = {
            let t = txn.open_table(MAIL_TENANT_EVENTS)?;
            let mut v: Vec<String> = Vec::new();
            for e in t.iter()? {
                let (k, _) = e?;
                let p = k.value().rsplit_once(':').map(|(p, _)| p.to_string()).unwrap_or_default();
                if v.last() != Some(&p) {
                    v.push(p);
                }
            }
            v
        };
        let mut removed = 0;
        let mut t = txn.open_table(MAIL_TENANT_EVENTS)?;
        for p in projects {
            let mut stale = Vec::new();
            for k in keys_with_prefix(&t, &p)? {
                let Some(v) = t.get(k.as_str())? else { continue };
                let ev: TenantMailEvent = decode(v.value())?;
                if ev.at >= cutoff {
                    break;
                }
                stale.push(k);
            }
            for k in stale {
                t.remove(k.as_str())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}
