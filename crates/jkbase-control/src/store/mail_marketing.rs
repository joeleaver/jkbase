//! Managed mail (M2b): the marketing stream's per-project state, the bulk-on-transactional flag,
//! retention and the daily admin digest (design §4(l)). The unsubscribe store is
//! `mail_unsub.rs`; re-subscribe and jkbase's confirmations are `mail_resub.rs`.
//!
//! Everything here is keyed by the outbound `mail_id`, so a project re-created under the same slug
//! starts with no unsubscribes to mail about and no reach.

use super::mail_sends::decode;
use super::*;
use crate::mail::policy::day_of;
use argon2::password_hash::rand_core::{OsRng, RngCore};
use std::collections::BTreeMap;

/// An Undo nonce lives this long (§4(l)).
pub const UNDO_TTL_SECS: u64 = 600;
/// One confirmation per (project, address) per this window.
pub const CONFIRM_WINDOW_SECS: u64 = 30 * 86_400;
/// The confirmation cap's floor, and its share of 30-day marketing reach (1%).
pub const CONFIRM_CAP_MIN: u64 = 20;
pub const CONFIRM_CAP_DIVISOR: u64 = 100;
/// The cap's window: confirmations sent in any 24 hours.
pub const CONFIRM_CAP_WINDOW_SECS: u64 = 86_400;
/// A confirmation link works this long, once.
pub const CONFIRM_TOKEN_TTL_SECS: u64 = 7 * 86_400;
/// A complaint about a confirmation stops confirmations to that address, from every project.
pub const CONFIRM_COMPLAINT_BLOCK_SECS: u64 = 180 * 86_400;
/// How long the edge holds a leased confirmation before it goes back to the queue.
pub const CONFIRM_LEASE_SECS: u64 = 900;
/// Marketing reach is counted over this window.
pub const REACH_WINDOW_SECS: u64 = 30 * 86_400;
/// Under "all", the confirmation page offers exceptions for lists sent on in this window.
pub const LISTS_SHOWN_SECS: u64 = 90 * 86_400;
/// The digest flags a queue whose oldest entry waited longer than this.
pub const QUEUE_DIGEST_AGE_SECS: u64 = 7 * 86_400;
/// The digest flags projects sending at least this many confirmations a day.
pub const CONFIRM_DIGEST_VOLUME: u64 = 200;
/// The same transactional body to more than this many recipients in a UTC day raises a flag.
pub const BULK_TX_RECIPIENTS: u64 = 50;
/// Tokens no send refreshed in this long are dropped (the unsubscribe record itself stays).
pub const TOKEN_IDLE_SECS: u64 = 365 * 86_400;
/// Confirmation ledger rows are kept as long as send rows (§4(j)).
pub const CONFIRM_RETENTION_SECS: u64 = 30 * 86_400;

/// One project's marketing state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MkState {
    pub mail_id: String,
    pub project_id: String,
    /// The unsubscribe-token MAC key (32 bytes, hex). Host-only.
    pub mac_key: String,
    /// Distinct addresses the marketing stream reached in the last 30 days.
    pub reach_30d: u64,
    /// When confirmations went out, last 24 hours (the cap's window).
    #[serde(default)]
    pub conf_sent: Vec<u64>,
    /// Confirmation complaints, last 24 hours (the digest only).
    #[serde(default)]
    pub conf_complaints: Vec<u64>,
    /// Outstanding leases, `conf_id` → expiry.
    #[serde(default)]
    pub leased: BTreeMap<String, u64>,
    /// Next queue sequence number, and entries in the queue.
    pub next_seq: u64,
    pub queued: u64,
    /// When a confirmation was last leased for this project: leases serve the least recently
    /// served project first (`Store::lease_confirmations`).
    #[serde(default)]
    pub last_lease_at: u64,
}

impl MkState {
    /// Confirmations allowed in any 24 hours: max(20, 1% of 30-day reach). Nothing but the
    /// project's own sending moves it (complaints don't shrink it).
    pub fn cap(&self) -> u64 {
        CONFIRM_CAP_MIN.max(self.reach_30d / CONFIRM_CAP_DIVISOR)
    }

    /// Drop sends and complaints that left the 24-hour window, and expired leases.
    pub(super) fn prune(&mut self, now: u64) {
        let from = now.saturating_sub(CONFIRM_CAP_WINDOW_SECS);
        self.conf_sent.retain(|t| *t > from);
        self.conf_complaints.retain(|t| *t > from);
        self.leased.retain(|_, until| *until > now);
    }
}

/// An admin flag for the digest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminFlag {
    pub project_id: String,
    pub kind: String,
    pub at: u64,
    pub note: String,
}

/// One project in the daily admin digest.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MailDigestEntry {
    pub project_id: String,
    pub mail_id: String,
    /// Age of the re-subscribe queue's oldest entry, if over 7 days.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_behind_secs: Option<u64>,
    pub queued: u64,
    pub confirmations_24h: u64,
    pub confirmation_complaints_24h: u64,
    /// Bulk-on-transactional flags raised today or yesterday.
    pub flags: Vec<AdminFlag>,
}

pub(super) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    OsRng.fill_bytes(&mut b);
    b
}

pub(super) fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// SHA-256 of `data`, lowercase hex: how confirmation-link tokens and Undo nonces are stored.
pub(super) fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    hex_lower(&sha2::Sha256::digest(data))
}

pub(super) fn u64_le(v: &[u8]) -> Option<u64> {
    v.try_into().ok().map(u64::from_le_bytes)
}

/// Every key of `table` starting with `prefix:` (the `:`-delimited namespaces this module uses).
pub(super) fn keys_with_prefix(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    prefix: &str,
) -> Result<Vec<String>> {
    let lo = format!("{prefix}:");
    let hi = format!("{prefix};");
    let mut out = Vec::new();
    for e in table.range(lo.as_str()..hi.as_str())? {
        out.push(e?.0.value().to_string());
    }
    Ok(out)
}

impl Store {
    pub(super) fn get_mk_in(txn: &impl ReadTxn, mail_id: &str) -> Result<Option<MkState>> {
        match txn.read_table(MAIL_MK_STATE)?.get(mail_id)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    /// The project's marketing state, created (with a fresh MAC key) on first use.
    pub(super) fn mk_or_create_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        project_id: &str,
    ) -> Result<MkState> {
        if let Some(mk) = Self::get_mk_in(txn, mail_id)? {
            return Ok(mk);
        }
        let mk = MkState {
            mail_id: mail_id.to_string(),
            project_id: project_id.to_string(),
            mac_key: hex_lower(&random_bytes::<32>()),
            ..Default::default()
        };
        Self::put_mk_in(txn, &mk)?;
        Ok(mk)
    }

    pub(super) fn put_mk_in(txn: &redb::WriteTransaction, mk: &MkState) -> Result<()> {
        txn.open_table(MAIL_MK_STATE)?
            .insert(mk.mail_id.as_str(), serde_json::to_vec(mk)?.as_slice())?;
        Ok(())
    }

    /// Count `n` recipients of a transactional body (`hash`, 32 hex) toward today's total, and
    /// raise the bulk-on-transactional flag the first time it passes [`BULK_TX_RECIPIENTS`]. A
    /// flag, not a refusal: an admin looks at the tenant (§4(l)).
    pub(super) fn count_tx_body_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        project_id: &str,
        hash: &str,
        n: u64,
        now: u64,
    ) -> Result<()> {
        if hash.len() != 32 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(());
        }
        let day = day_of(now);
        let key = format!("{mail_id}:{day:010}:{}", hash.to_ascii_lowercase());
        let mut counts = txn.open_table(MAIL_BODY_COUNTS)?;
        let before = counts
            .get(key.as_str())?
            .and_then(|v| u64_le(v.value()))
            .unwrap_or(0);
        let after = before.saturating_add(n);
        counts.insert(key.as_str(), after.to_le_bytes().as_slice())?;
        drop(counts);
        if before <= BULK_TX_RECIPIENTS && after > BULK_TX_RECIPIENTS {
            let flag = AdminFlag {
                project_id: project_id.to_string(),
                kind: "bulk_on_transactional".into(),
                at: now,
                note: format!(
                    "one body to more than {BULK_TX_RECIPIENTS} recipients today on the transactional stream"
                ),
            };
            let fk = format!("{day:010}:{mail_id}:bulk_on_transactional");
            let mut flags = txn.open_table(MAIL_ADMIN_FLAGS)?;
            if flags.get(fk.as_str())?.is_none() {
                flags.insert(fk.as_str(), serde_json::to_vec(&flag)?.as_slice())?;
                tracing::warn!(
                    project = %project_id,
                    "mail: bulk-on-transactional flag (same body to over {BULK_TX_RECIPIENTS} recipients today)"
                );
            }
        }
        Ok(())
    }

    /// The daily admin digest (§4(l)): projects whose re-subscribe queue is over 7 days behind,
    /// whose confirmations drew complaints or are high-volume, or that were flagged for bulk mail
    /// on the transactional stream. Only projects with something to say are listed.
    pub fn mail_admin_digest(&self, now: u64) -> Result<Vec<MailDigestEntry>> {
        let txn = self.db.begin_read()?;
        let mut out: BTreeMap<String, MailDigestEntry> = BTreeMap::new();
        let queue = txn.open_table(MAIL_RESUB_QUEUE)?;
        for e in txn.open_table(MAIL_MK_STATE)?.iter()? {
            let mut mk: MkState = decode(e?.1.value())?;
            mk.prune(now);
            let mut entry = MailDigestEntry {
                project_id: mk.project_id.clone(),
                mail_id: mk.mail_id.clone(),
                queued: mk.queued,
                confirmations_24h: mk.conf_sent.len() as u64,
                confirmation_complaints_24h: mk.conf_complaints.len() as u64,
                ..Default::default()
            };
            let lo = format!("{}:", mk.mail_id);
            let hi = format!("{};", mk.mail_id);
            // The head is the entry due earliest: how long it has been due is how far behind.
            if let Some(first) = queue.range(lo.as_str()..hi.as_str())?.next() {
                let q: QueueEntry = decode(first?.1.value())?;
                let age = now.saturating_sub(q.not_before.max(q.requested_at));
                if age > QUEUE_DIGEST_AGE_SECS {
                    entry.queue_behind_secs = Some(age);
                }
            }
            if entry.queue_behind_secs.is_some()
                || entry.confirmation_complaints_24h > 0
                || entry.confirmations_24h >= CONFIRM_DIGEST_VOLUME
            {
                out.insert(mk.mail_id.clone(), entry);
            }
        }
        let today = day_of(now);
        for day in [today.saturating_sub(1), today] {
            let lo = format!("{day:010}:");
            let hi = format!("{day:010};");
            for e in txn
                .open_table(MAIL_ADMIN_FLAGS)?
                .range(lo.as_str()..hi.as_str())?
            {
                let (k, v) = e?;
                let flag: AdminFlag = decode(v.value())?;
                let mail_id = k.value().split(':').nth(1).unwrap_or_default().to_string();
                out.entry(mail_id.clone())
                    .or_insert_with(|| MailDigestEntry {
                        project_id: flag.project_id.clone(),
                        mail_id,
                        ..Default::default()
                    })
                    .flags
                    .push(flag);
            }
        }
        Ok(out.into_values().collect())
    }

    /// Teardown of a project's marketing data (its outbound row is being deleted). Confirmation
    /// links of a gone project stop working because their `mail_id` has no state any more; the
    /// retention sweep removes them, and the confirmation ledger ages out.
    pub(super) fn drop_marketing_in(txn: &redb::WriteTransaction, mail_id: &str) -> Result<()> {
        txn.open_table(MAIL_MK_STATE)?.remove(mail_id)?;
        {
            let mut index = txn.open_table(MAIL_UNSUB_TOKEN_INDEX)?;
            let mut tokens = txn.open_table(MAIL_UNSUB_TOKENS)?;
            for k in keys_with_prefix(&index, mail_id)? {
                if let Some(id) = index.remove(k.as_str())? {
                    let id = String::from_utf8_lossy(id.value()).into_owned();
                    tokens.remove(id.as_str())?;
                }
            }
        }
        {
            let mut reach = txn.open_table(MAIL_MK_REACH)?;
            let mut by_time = txn.open_table(MAIL_MK_REACH_BY_TIME)?;
            for k in keys_with_prefix(&reach, mail_id)? {
                if let Some(v) = reach.remove(k.as_str())?
                    && let Some(t) = u64_le(v.value())
                {
                    by_time.remove(format!("{t:020}:{k}").as_str())?;
                }
            }
        }
        for table in [
            MAIL_UNSUB,
            MAIL_MK_LISTS,
            MAIL_RESUB_QUEUE,
            MAIL_RESUB_PENDING,
            MAIL_BODY_COUNTS,
        ] {
            let mut t = txn.open_table(table)?;
            for k in keys_with_prefix(&t, mail_id)? {
                t.remove(k.as_str())?;
            }
        }
        let mut events = txn.open_table(MAIL_TENANT_EVENTS)?;
        for k in keys_with_prefix(&events, mail_id)? {
            events.remove(k.as_str())?;
        }
        txn.open_table(MAIL_TENANT_EVENT_SEQ)?.remove(mail_id)?;
        Ok(())
    }

    /// Retention for the marketing tables (part of the hourly ledger sweep). Returns rows removed.
    pub(super) fn gc_marketing_in(txn: &redb::WriteTransaction, now: u64) -> Result<usize> {
        let mut removed = 0usize;
        // Marketing state of a `mail_id` no outbound row holds (a project deleted, or its slug's
        // stale row replaced, while a step failed): dropped whole. Fail closed: a row that can't
        // be read is an error, never "no project holds this", which would wipe its unsubscribes.
        let mut held = std::collections::BTreeSet::new();
        for e in txn.open_table(MAIL_OUTBOUND)?.iter()? {
            held.insert(decode::<MailOutbound>(e?.1.value())?.mail_id);
        }
        let orphans: Vec<String> = txn
            .open_table(MAIL_MK_STATE)?
            .iter()?
            .filter_map(|e| e.ok())
            .map(|(k, _)| k.value().to_string())
            .filter(|m| !held.contains(m))
            .collect();
        for m in orphans {
            Self::drop_marketing_in(txn, &m)?;
            removed += 1;
        }
        // Reach older than 30 days, through the time index; each one leaves its project's count.
        let cutoff = now.saturating_sub(REACH_WINDOW_SECS);
        let stale: Vec<String> = {
            let by_time = txn.open_table(MAIL_MK_REACH_BY_TIME)?;
            let hi = format!("{cutoff:020}");
            let mut v = Vec::new();
            for e in by_time.range(..hi.as_str())? {
                v.push(e?.0.value().to_string());
            }
            v
        };
        let mut drops: BTreeMap<String, u64> = BTreeMap::new();
        for k in stale {
            txn.open_table(MAIL_MK_REACH_BY_TIME)?.remove(k.as_str())?;
            let Some((_, reach_key)) = k.split_once(':') else {
                continue;
            };
            txn.open_table(MAIL_MK_REACH)?.remove(reach_key)?;
            if let Some((mail_id, _)) = reach_key.split_once(':') {
                *drops.entry(mail_id.to_string()).or_default() += 1;
            }
            removed += 1;
        }
        for (mail_id, n) in drops {
            if let Some(mut mk) = Self::get_mk_in(txn, &mail_id)? {
                mk.reach_30d = mk.reach_30d.saturating_sub(n);
                Self::put_mk_in(txn, &mk)?;
            }
        }
        // Lists not sent on in 90 days; body counts before yesterday; flags older than a week.
        let list_cutoff = now.saturating_sub(LISTS_SHOWN_SECS);
        removed += sweep(txn, MAIL_MK_LISTS, |_, v| {
            u64_le(v).is_none_or(|t| t < list_cutoff)
        })?;
        let yesterday = day_of(now).saturating_sub(1);
        removed += sweep(txn, MAIL_BODY_COUNTS, |k, _| {
            k.split(':')
                .nth(1)
                .and_then(|d| d.parse::<u64>().ok())
                .is_none_or(|d| d < yesterday)
        })?;
        let flag_day = day_of(now).saturating_sub(7);
        removed += sweep(txn, MAIL_ADMIN_FLAGS, |k, _| {
            k.split(':')
                .next()
                .and_then(|d| d.parse::<u64>().ok())
                .is_none_or(|d| d < flag_day)
        })?;
        // Expired confirmation blocks.
        removed += sweep(txn, MAIL_CONF_BLOCK, |_, v| {
            serde_json::from_slice::<ConfirmBlock>(v).map_or(true, |b| b.until <= now)
        })?;
        // Confirmation links: used, expired, or of a project that's gone.
        let live: std::collections::BTreeSet<String> = txn
            .open_table(MAIL_MK_STATE)?
            .iter()?
            .filter_map(|e| e.ok())
            .map(|(k, _)| k.value().to_string())
            .collect();
        removed += sweep(txn, MAIL_CONFIRM_TOKENS, |_, v| {
            serde_json::from_slice::<ConfirmToken>(v).map_or(true, |t| {
                t.used || t.expires <= now || !live.contains(&t.mail_id)
            })
        })?;
        // Unsubscribe tokens no send has refreshed in a year (the record they made stays).
        let idle = now.saturating_sub(TOKEN_IDLE_SECS);
        let stale: Vec<(String, String)> = {
            let tokens = txn.open_table(MAIL_UNSUB_TOKENS)?;
            let mut v = Vec::new();
            for e in tokens.iter()? {
                let (k, val) = e?;
                if let Ok(t) = serde_json::from_slice::<UnsubToken>(val.value())
                    && (t.last_sent < idle || !live.contains(&t.mail_id))
                {
                    v.push((k.value().to_string(), t.index_key()));
                }
            }
            v
        };
        for (id, index_key) in stale {
            txn.open_table(MAIL_UNSUB_TOKENS)?.remove(id.as_str())?;
            txn.open_table(MAIL_UNSUB_TOKEN_INDEX)?
                .remove(index_key.as_str())?;
            removed += 1;
        }
        // The confirmation ledger, with its provider-id entries.
        let conf_cutoff = now.saturating_sub(CONFIRM_RETENTION_SECS);
        let stale: Vec<ConfirmSend> = txn
            .open_table(MAIL_CONFIRMS)?
            .iter()?
            .filter_map(|e| e.ok())
            .filter_map(|(_, v)| serde_json::from_slice::<ConfirmSend>(v.value()).ok())
            .filter(|c| c.created_unix < conf_cutoff)
            .collect();
        for c in stale {
            txn.open_table(MAIL_CONFIRMS)?.remove(c.conf_id.as_str())?;
            if let ConfirmState::Submitted {
                provider_message_id,
                ..
            } = &c.state
            {
                txn.open_table(MAIL_CONF_PROVIDER_IDS)?
                    .remove(provider_message_id.as_str())?;
            }
            removed += 1;
        }
        removed += Self::gc_tenant_events_in(txn, now)?;
        Ok(removed)
    }
}

/// Remove every row of `table` for which `stale(key, value)` holds.
fn sweep(
    txn: &redb::WriteTransaction,
    table: TableDefinition<&str, &[u8]>,
    stale: impl Fn(&str, &[u8]) -> bool,
) -> Result<usize> {
    let mut t = txn.open_table(table)?;
    let keys: Vec<String> = t
        .iter()?
        .filter_map(|e| e.ok())
        .filter(|(k, v)| stale(k.value(), v.value()))
        .map(|(k, _)| k.value().to_string())
        .collect();
    for k in &keys {
        t.remove(k.as_str())?;
    }
    Ok(keys.len())
}
