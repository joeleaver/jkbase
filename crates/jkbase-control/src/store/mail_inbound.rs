//! Managed mail (M4): the inbound ledger, daily counts and the per-project signing secret
//! (docs/managed-mail-design.md §4(g), §4(i), §4(j)). Who mail is taken for, and the cap, are
//! [`super::mail_inbound_gate`]'s.
//!
//! The ledger holds envelope metadata only (ids, envelope from and to, size, source address,
//! outcome, times; never a subject or body, P0-MAIL-10), one row per accepted (message, project,
//! recipient), kept 30 days. A copy is settled exactly once: delivered or failed.

use super::mail_sends::decode;
use super::*;
use crate::mail::policy::day_of;
use jkbase_common::mail_address::canonical_address;

/// How long an inbound ledger row is kept (§4(j)).
pub const INBOUND_RETENTION_SECS: u64 = 30 * 86_400;
/// Daily counters are kept a week past their day.
const INBOUND_DAY_RETENTION_DAYS: u64 = 8;
/// Recipients per SMTP transaction the edge accepts (§4(b)); a report naming more isn't ours.
pub const MAX_INBOUND_RECIPIENTS: usize = 100;
/// Longest in id the edge mints (`in_` + 32 hex).
const MAX_IN_ID: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InboundState {
    /// Spooled at the edge; not yet delivered.
    Queued,
    /// The app answered 2xx.
    Delivered { at: u64 },
    /// Never delivered (the app refused it, inbound was turned off, the retry window ran out).
    Failed { reason: String, at: u64 },
    #[serde(other)]
    Unknown,
}

/// One accepted recipient's copy, as the owner's log shows it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundRecord {
    pub in_id: String,
    pub project_id: String,
    /// The recipient as accepted (local part as received, domain canonical).
    pub recipient: String,
    pub envelope_from: String,
    pub remote_ip: String,
    pub size: u64,
    pub created_unix: u64,
    #[serde(flatten)]
    pub state: InboundState,
}

/// What [`Store::settle_mail_inbound`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum InboundSettle {
    Applied,
    /// Already settled (a retried report).
    AlreadyDone,
    /// No such copy.
    Unknown,
}

/// One row per (message, project, mailbox): the recipient in its canonical form, so `a@bücher.de`
/// and `a@xn--bcher-kva.de` are one row, counted once. `None`: no such mailbox (no row has it).
pub(super) fn row_key(in_id: &str, project_id: &str, recipient: &str) -> Option<String> {
    let r = canonical_address(recipient)?;
    Some(format!("{in_id}|{project_id}|{r}"))
}

pub(super) fn index_key(project_id: &str, created: u64, row: &str) -> String {
    format!("{project_id}:{created:020}:{row}")
}

pub(super) fn daily_key(project_id: &str, day: u64) -> String {
    format!("{project_id}:{day:010}")
}

pub(super) fn valid_in_id(id: &str) -> bool {
    id.starts_with("in_") && id.len() <= MAX_IN_ID && id[3..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// Split an addr-spec into the (local part, domain) of its canonical form ([`canonical_address`]:
/// the domain in A-labels, the form mail domains are stored in). An address with no canonical
/// form (a quoted local part that isn't a dot-atom, a trailing dot, a domain that isn't a
/// hostname) is refused.
pub fn split_recipient(addr: &str) -> Option<(String, String)> {
    let canonical = canonical_address(addr)?;
    let (local, domain) = canonical.rsplit_once('@')?;
    Some((local.to_string(), domain.to_string()))
}

impl Store {
    pub fn get_mail_inbound(
        &self,
        in_id: &str,
        project_id: &str,
        recipient: &str,
    ) -> Result<Option<InboundRecord>> {
        let Some(key) = row_key(in_id, project_id, recipient) else {
            return Ok(None);
        };
        let txn = self.db.begin_read()?;
        let t = txn.open_table(MAIL_INBOUND)?;
        match t.get(key.as_str())? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    /// Settle a queued copy as delivered or failed. Only `Queued` moves.
    pub fn settle_mail_inbound(
        &self,
        in_id: &str,
        project_id: &str,
        recipient: &str,
        state: InboundState,
    ) -> Result<InboundSettle> {
        let Some(key) = row_key(in_id, project_id, recipient) else {
            return Ok(InboundSettle::Unknown);
        };
        let txn = self.db.begin_write()?;
        let out = {
            let mut t = txn.open_table(MAIL_INBOUND)?;
            let existing = t.get(key.as_str())?.map(|v| v.value().to_vec());
            match existing {
                None => InboundSettle::Unknown,
                Some(v) => {
                    let mut rec: InboundRecord = decode(&v)?;
                    if rec.state != InboundState::Queued {
                        InboundSettle::AlreadyDone
                    } else {
                        rec.state = state;
                        t.insert(key.as_str(), serde_json::to_vec(&rec)?.as_slice())?;
                        InboundSettle::Applied
                    }
                }
            }
        };
        txn.commit()?;
        Ok(out)
    }

    /// The project's inbound log, newest first.
    pub fn list_mail_inbound(&self, project_id: &str, limit: usize) -> Result<Vec<InboundRecord>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(MAIL_INBOUND_BY_PROJECT)?;
        let rows = txn.open_table(MAIL_INBOUND)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for e in index.range(lo.as_str()..hi.as_str())?.rev() {
            let (_, v) = e?;
            let key = String::from_utf8_lossy(v.value()).into_owned();
            if let Some(row) = rows.get(key.as_str())? {
                let rec: InboundRecord = decode(row.value())?;
                if rec.project_id == project_id {
                    out.push(rec);
                }
            }
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// The project's inbound signing secret, minted on first use and kept across deploys (the
    /// app reads it from its env, baked at deploy; the server signs with the stored copy).
    pub fn mail_inbound_secret(&self, project_id: &str) -> Result<String> {
        if let Some(s) = self.get_mail_inbound_secret(project_id)? {
            return Ok(s);
        }
        let txn = self.db.begin_write()?;
        let secret = {
            let mut t = txn.open_table(MAIL_INBOUND_SECRETS)?;
            let existing = t
                .get(project_id)?
                .map(|v| String::from_utf8_lossy(v.value()).into_owned());
            match existing {
                Some(s) => s,
                None => {
                    let s = auth::generate_mail_signing_secret();
                    t.insert(project_id, s.as_bytes())?;
                    s
                }
            }
        };
        txn.commit()?;
        Ok(secret)
    }

    pub fn get_mail_inbound_secret(&self, project_id: &str) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(MAIL_INBOUND_SECRETS)?;
        Ok(t.get(project_id)?
            .map(|v| String::from_utf8_lossy(v.value()).into_owned()))
    }

    /// Teardown: drop the project's secret, ledger, counts and reservations, so a recreated same-slug project inherits
    /// neither.
    pub fn delete_mail_inbound(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            txn.open_table(MAIL_INBOUND_SECRETS)?.remove(project_id)?;
            let lo = format!("{project_id}:");
            let hi = format!("{project_id};");
            let mut index = txn.open_table(MAIL_INBOUND_BY_PROJECT)?;
            let entries: Vec<(String, String)> = index
                .range(lo.as_str()..hi.as_str())?
                .filter_map(|e| e.ok())
                .map(|(k, v)| {
                    (
                        k.value().to_string(),
                        String::from_utf8_lossy(v.value()).into_owned(),
                    )
                })
                .collect();
            let mut rows = txn.open_table(MAIL_INBOUND)?;
            for (k, row) in entries {
                index.remove(k.as_str())?;
                rows.remove(row.as_str())?;
            }
            let mut daily = txn.open_table(MAIL_INBOUND_DAILY)?;
            let days: Vec<String> = daily
                .range(lo.as_str()..hi.as_str())?
                .filter_map(|e| e.ok())
                .map(|(k, _)| k.value().to_string())
                .collect();
            for k in days {
                daily.remove(k.as_str())?;
            }
            let mut held = txn.open_table(MAIL_INBOUND_RESERVED)?;
            let held_keys: Vec<String> = held
                .iter()?
                .filter_map(|e| e.ok())
                .map(|(k, _)| k.value().to_string())
                .filter(|k| k.split('|').nth(1) == Some(project_id))
                .collect();
            for k in held_keys {
                held.remove(k.as_str())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Retention: rows past [`INBOUND_RETENTION_SECS`], day counters past a week, and stale cap
    /// reservations. A mailbox's copies have rules of their own ([`super::mailbox_held`]).
    pub fn gc_mail_inbound(&self, now: u64) -> Result<usize> {
        let txn = self.db.begin_write()?;
        let mut removed = 0;
        {
            let cutoff = now.saturating_sub(INBOUND_RETENTION_SECS);
            let mut index = txn.open_table(MAIL_INBOUND_BY_PROJECT)?;
            let stale: Vec<(String, String)> = index
                .iter()?
                .filter_map(|e| e.ok())
                .filter(|(k, _)| {
                    let k = k.value();
                    // `{project}:{created:020}:{row}`; the row key holds no ':' before its '|'.
                    k.split(':')
                        .nth(1)
                        .and_then(|c| c.parse::<u64>().ok())
                        .is_some_and(|c| c < cutoff)
                })
                .map(|(k, v)| {
                    (
                        k.value().to_string(),
                        String::from_utf8_lossy(v.value()).into_owned(),
                    )
                })
                .collect();
            let mut rows = txn.open_table(MAIL_INBOUND)?;
            for (k, row) in stale {
                index.remove(k.as_str())?;
                rows.remove(row.as_str())?;
                removed += 1;
            }
            let oldest_day = day_of(now).saturating_sub(INBOUND_DAY_RETENTION_DAYS);
            let mut daily = txn.open_table(MAIL_INBOUND_DAILY)?;
            let old: Vec<String> = daily
                .iter()?
                .filter_map(|e| e.ok())
                .map(|(k, _)| k.value().to_string())
                .filter(|k| {
                    k.rsplit(':')
                        .next()
                        .and_then(|d| d.parse::<u64>().ok())
                        .is_some_and(|d| d < oldest_day)
                })
                .collect();
            for k in old {
                daily.remove(k.as_str())?;
                removed += 1;
            }
            removed += Self::gc_mail_inbound_reserved_in(&txn, now)?;
        }
        removed += Self::gc_mailbox_copies_in(&txn, now)?;
        txn.commit()?;
        Ok(removed)
    }
}
