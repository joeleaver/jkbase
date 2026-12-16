//! Managed mail (M2b): the per-project unsubscribe store (design §4(l), P0-MAIL-11).
//!
//! **Tokens.** Every marketing send gets a token for its (project, list, recipient) row: a random
//! 128-bit row id plus a 64-bit HMAC of it under the project's key, base32 (39 characters). It
//! reveals nothing and can't be forged or enumerated. A token can only *unsubscribe*: assume it
//! leaks to the tenant (ARF reports and auto-replies quote full headers), so nothing a token does
//! can lift a block, except the Undo below.
//!
//! **Records.** One row per (project, folded address) holds the newest record per scope ("all",
//! or a list) with a per-row sequence number. A send to list `L` is dropped unless the newest
//! record for `L` is a re-subscribe newer than the newest "all" (so "all" also blocks lists that
//! don't exist yet, a later "all" overrides every exception, and lifting "all" leaves per-list
//! unsubscribes in place).
//!
//! **Undo.** A POST that creates a record gets a nonce (stored hashed, single use, 10 minutes)
//! that reverts exactly that record. Every unsubscribe request of the (project, address), by
//! either path, and including one that changes nothing, first voids the slot, so a tenant
//! replaying a leaked token can undo at most its own unsubscribe.

use super::mail_marketing::{
    MkState, UNDO_TTL_SECS, hex_decode, hex_lower, random_bytes, sha256_hex, u64_le,
};
use super::mail_sends::decode;
use super::*;
use hmac::{Hmac, Mac};
use jkbase_common::mail_marketing::{
    LookupResponse, MAILTO_PREFIX, Scope, UnsubHeaders, UnsubResponse, UnsubVia, base32_decode,
    base32_encode, plausible_unsub_token,
};
use std::collections::BTreeMap;

type HmacSha256 = Hmac<sha2::Sha256>;

const ALL_KEY: &str = "all";

fn list_key(list: &str) -> String {
    format!("list:{list}")
}

fn scope_key(s: &Scope) -> String {
    match s {
        Scope::All => ALL_KEY.to_string(),
        Scope::List(l) => list_key(l),
    }
}

pub(super) fn scope_of_key(k: &str) -> Option<Scope> {
    if k == ALL_KEY {
        return Some(Scope::All);
    }
    k.strip_prefix("list:").map(|l| Scope::List(l.to_string()))
}

/// One (project, list, recipient) token row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnsubToken {
    pub mail_id: String,
    pub project_id: String,
    pub list: String,
    pub address: String,
    /// The verified From domain of the newest send with this token (shown on the page).
    pub sender_domain: String,
    pub last_sent: u64,
}

impl UnsubToken {
    pub(super) fn index_key(&self) -> String {
        format!("{}:{}:{}", self.mail_id, self.list, self.address)
    }
}

/// The newest record of one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeRecord {
    /// `true` = unsubscribed, `false` = re-subscribed (an exception, under "all").
    pub unsub: bool,
    pub seq: u64,
    pub at: u64,
}

/// The one outstanding Undo of an address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoSlot {
    pub token_id: String,
    pub nonce_hash: String,
    pub scope: String,
    /// The record the POST created; the Undo applies only while it is still the newest.
    pub seq: u64,
    pub prev: Option<ScopeRecord>,
    pub expires: u64,
}

/// One address's unsubscribe state in one project.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnsubState {
    pub address: String,
    /// `all` / `list:<name>` → newest record.
    #[serde(default)]
    pub scopes: BTreeMap<String, ScopeRecord>,
    pub next_seq: u64,
    #[serde(default)]
    pub undo: Option<UndoSlot>,
    /// The From domain of the newest marketing send to this address (a confirmation names it).
    pub sender_domain: String,
    /// When jkbase last sent this address a confirmation for this project (the 30-day window).
    #[serde(default)]
    pub last_confirm_at: Option<u64>,
}

impl UnsubState {
    /// Whether a send to `list` is dropped.
    pub fn blocks(&self, list: &str) -> bool {
        let l = self.scopes.get(&list_key(list));
        if l.is_some_and(|r| r.unsub) {
            return true;
        }
        match self.scopes.get(ALL_KEY) {
            Some(a) if a.unsub => !l.is_some_and(|r| !r.unsub && r.seq > a.seq),
            _ => false,
        }
    }

    /// Whether "all" is unsubscribed with no exception under it: a new "all" would change nothing.
    /// With an exception standing, a new "all" is newer than it and ends it.
    pub fn all_in_force(&self) -> bool {
        match self.scopes.get(ALL_KEY) {
            Some(a) if a.unsub => !self
                .scopes
                .iter()
                .any(|(k, r)| k != ALL_KEY && !r.unsub && r.seq > a.seq),
            _ => false,
        }
    }

    /// Whether anything is unsubscribed (what a confirmation could lift).
    pub fn has_unsub(&self) -> bool {
        self.scopes.values().any(|r| r.unsub)
    }

    pub(super) fn record(
        &mut self,
        scope: String,
        unsub: bool,
        now: u64,
    ) -> (u64, Option<ScopeRecord>) {
        self.next_seq += 1;
        let seq = self.next_seq;
        let prev = self.scopes.insert(
            scope,
            ScopeRecord {
                unsub,
                seq,
                at: now,
            },
        );
        (seq, prev)
    }
}

pub(super) fn unsub_key(mail_id: &str, folded: &str) -> String {
    format!("{mail_id}:{folded}")
}

fn mac8(key_hex: &str, id: &[u8]) -> Option<[u8; 8]> {
    let key = hex_decode(key_hex)?;
    let mut m = HmacSha256::new_from_slice(&key).ok()?;
    m.update(b"jkbase-unsub-v1:");
    m.update(id);
    let full = m.finalize().into_bytes();
    let mut out = [0u8; 8];
    out.copy_from_slice(&full[..8]);
    Some(out)
}

/// The headers a marketing message carries (P0-MAIL-11). The mailto address is named only when
/// `mailto_suffix` is given, which is when jkbase's inbound MX receives it: an address nobody
/// reads would lose the unsubscribes of every client that uses it.
pub fn unsub_headers(token: &str, web_host: &str, mailto_suffix: Option<&str>) -> UnsubHeaders {
    let https = format!("<https://{web_host}/u/{token}>");
    UnsubHeaders {
        list_unsubscribe: match mailto_suffix {
            Some(s) => format!("{https}, <mailto:{MAILTO_PREFIX}{token}@unsub.{s}>"),
            None => https,
        },
        list_unsubscribe_post: "List-Unsubscribe=One-Click".to_string(),
    }
}

impl Store {
    pub(super) fn get_unsub_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        folded: &str,
    ) -> Result<Option<UnsubState>> {
        match txn
            .open_table(MAIL_UNSUB)?
            .get(unsub_key(mail_id, folded).as_str())?
        {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    pub(super) fn put_unsub_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        st: &UnsubState,
    ) -> Result<()> {
        txn.open_table(MAIL_UNSUB)?.insert(
            unsub_key(mail_id, &st.address).as_str(),
            serde_json::to_vec(st)?.as_slice(),
        )?;
        Ok(())
    }

    /// The gate's question for a marketing send: is `folded` unsubscribed from `list`?
    pub(super) fn unsub_blocks_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        folded: &str,
        list: &str,
    ) -> Result<Option<&'static str>> {
        let Some(st) = Self::get_unsub_in(txn, mail_id, folded)? else {
            return Ok(None);
        };
        if !st.blocks(list) {
            return Ok(None);
        }
        let all = st.scopes.get(ALL_KEY).is_some_and(|r| r.unsub)
            && !st.scopes.get(&list_key(list)).is_some_and(|r| r.unsub);
        Ok(Some(if all {
            "all of this project's marketing"
        } else {
            "this list"
        }))
    }

    /// The token for a marketing send to `folded` on `list`, minted at the gate (the row exists
    /// from the send on) or reused from an earlier send.
    pub(super) fn mint_unsub_token_in(
        txn: &redb::WriteTransaction,
        mk: &MkState,
        list: &str,
        folded: &str,
        sender_domain: &str,
        now: u64,
    ) -> Result<String> {
        let index_key = format!("{}:{list}:{folded}", mk.mail_id);
        let existing = txn
            .open_table(MAIL_UNSUB_TOKEN_INDEX)?
            .get(index_key.as_str())?
            .map(|v| String::from_utf8_lossy(v.value()).into_owned());
        let id_hex = match existing {
            Some(id) => id,
            None => {
                let id = hex_lower(&random_bytes::<16>());
                txn.open_table(MAIL_UNSUB_TOKEN_INDEX)?
                    .insert(index_key.as_str(), id.as_bytes())?;
                id
            }
        };
        let row = UnsubToken {
            mail_id: mk.mail_id.clone(),
            project_id: mk.project_id.clone(),
            list: list.to_string(),
            address: folded.to_string(),
            sender_domain: sender_domain.to_string(),
            last_sent: now,
        };
        txn.open_table(MAIL_UNSUB_TOKENS)?
            .insert(id_hex.as_str(), serde_json::to_vec(&row)?.as_slice())?;
        let id = hex_decode(&id_hex).ok_or_else(|| anyhow::anyhow!("corrupt token id"))?;
        let mac = mac8(&mk.mac_key, &id).ok_or_else(|| anyhow::anyhow!("corrupt token key"))?;
        let mut raw = id;
        raw.extend_from_slice(&mac);
        Ok(base32_encode(&raw))
    }

    /// Resolve a token: well-formed, the row exists, and its MAC verifies under the row's
    /// project key (constant-time).
    pub(super) fn resolve_unsub_token_in(
        txn: &redb::WriteTransaction,
        token: &str,
    ) -> Result<Option<(String, UnsubToken)>> {
        if !plausible_unsub_token(token) {
            return Ok(None);
        }
        let Some(raw) = base32_decode(token) else {
            return Ok(None);
        };
        let (id, mac) = raw.split_at(16);
        let id_hex = hex_lower(id);
        let row: UnsubToken = match txn.open_table(MAIL_UNSUB_TOKENS)?.get(id_hex.as_str())? {
            Some(v) => decode(v.value())?,
            None => return Ok(None),
        };
        let Some(mk) = Self::get_mk_in(txn, &row.mail_id)? else {
            return Ok(None);
        };
        let Some(key) = hex_decode(&mk.mac_key) else {
            return Ok(None);
        };
        let mut m = HmacSha256::new_from_slice(&key)?;
        m.update(b"jkbase-unsub-v1:");
        m.update(id);
        if m.verify_truncated_left(mac).is_err() {
            return Ok(None);
        }
        Ok(Some((id_hex, row)))
    }

    /// Whether a token could be one of ours at all: well-formed and naming a stored row. A read
    /// transaction, so a flood of made-up tokens from the public pages never queues for the
    /// store's single writer; only a token that passes goes on to the full check.
    fn unsub_token_row_exists(&self, token: &str) -> Result<bool> {
        if !plausible_unsub_token(token) {
            return Ok(false);
        }
        let Some(raw) = base32_decode(token) else {
            return Ok(false);
        };
        let txn = self.db.begin_read()?;
        Ok(txn
            .open_table(MAIL_UNSUB_TOKENS)?
            .get(hex_lower(&raw[..16]).as_str())?
            .is_some())
    }

    /// What a token names, for the GET page. Changes nothing (link scanners prefetch GETs).
    pub fn lookup_unsub_token(&self, token: &str) -> Result<LookupResponse> {
        if !self.unsub_token_row_exists(token)? {
            return Ok(LookupResponse::Unknown);
        }
        // A write transaction only to share the resolver; dropped, never committed.
        let txn = self.db.begin_write()?;
        Ok(match Self::resolve_unsub_token_in(&txn, token)? {
            Some((_, row)) => LookupResponse::Found {
                list: row.list,
                sender_domain: row.sender_domain,
            },
            None => LookupResponse::Unknown,
        })
    }

    /// Record an unsubscribe from the token's list (or from all of the project's marketing).
    pub fn record_unsubscribe(
        &self,
        token: &str,
        all: bool,
        via: UnsubVia,
        now: u64,
    ) -> Result<UnsubResponse> {
        if !self.unsub_token_row_exists(token)? {
            return Ok(UnsubResponse::Unknown);
        }
        let txn = self.db.begin_write()?;
        let Some((token_id, row)) = Self::resolve_unsub_token_in(&txn, token)? else {
            return Ok(UnsubResponse::Unknown);
        };
        let mut st =
            Self::get_unsub_in(&txn, &row.mail_id, &row.address)?.unwrap_or_else(|| UnsubState {
                address: row.address.clone(),
                sender_domain: row.sender_domain.clone(),
                ..Default::default()
            });
        // Every request voids the outstanding Undo, whether or not it changes anything.
        st.undo = None;
        let scope = if all {
            Scope::All
        } else {
            Scope::List(row.list.clone())
        };
        let already = match &scope {
            Scope::All => st.all_in_force(),
            Scope::List(l) => st.blocks(l),
        };
        let mut undo = None;
        if !already {
            let key = scope_key(&scope);
            let (seq, prev) = st.record(key.clone(), true, now);
            if via == UnsubVia::Https {
                let nonce = base32_encode(&random_bytes::<16>());
                st.undo = Some(UndoSlot {
                    token_id,
                    nonce_hash: sha256_hex(nonce.as_bytes()),
                    scope: key,
                    seq,
                    prev,
                    expires: now + UNDO_TTL_SECS,
                });
                undo = Some(nonce);
            }
            Self::push_tenant_event_in(
                &txn,
                &row.mail_id,
                TenantMailEvent::unsubscribe(
                    TenantEventKind::Unsubscribed,
                    &row.address,
                    vec![scope],
                    Some(via),
                    now,
                ),
            )?;
        }
        Self::put_unsub_in(&txn, &row.mail_id, &st)?;
        txn.commit()?;
        Ok(UnsubResponse::Done {
            changed: !already,
            undo,
            list: row.list,
            sender_domain: row.sender_domain,
        })
    }

    /// Revert the record the HTTPS POST that returned `nonce` created. Single use; only within
    /// 10 minutes; only while that record is still the newest for its scope.
    pub fn undo_unsubscribe(&self, token: &str, nonce: &str, now: u64) -> Result<bool> {
        if !self.unsub_token_row_exists(token)? {
            return Ok(false);
        }
        let txn = self.db.begin_write()?;
        let Some((token_id, row)) = Self::resolve_unsub_token_in(&txn, token)? else {
            return Ok(false);
        };
        let Some(mut st) = Self::get_unsub_in(&txn, &row.mail_id, &row.address)? else {
            return Ok(false);
        };
        let Some(slot) = st.undo.clone() else {
            return Ok(false);
        };
        // A wrong nonce leaves the slot alone: guessing can't burn the recipient's Undo.
        if slot.token_id != token_id
            || !constant_time_eq(
                slot.nonce_hash.as_bytes(),
                sha256_hex(nonce.as_bytes()).as_bytes(),
            )
        {
            return Ok(false);
        }
        st.undo = None;
        let current = st.scopes.get(&slot.scope).copied();
        let undone = slot.expires > now && current.is_some_and(|r| r.seq == slot.seq);
        if undone {
            match slot.prev {
                Some(p) => st.scopes.insert(slot.scope.clone(), p),
                None => st.scopes.remove(&slot.scope),
            };
            if let Some(scope) = scope_of_key(&slot.scope) {
                Self::push_tenant_event_in(
                    &txn,
                    &row.mail_id,
                    TenantMailEvent::unsubscribe(
                        TenantEventKind::UnsubscribeUndone,
                        &row.address,
                        vec![scope],
                        None,
                        now,
                    ),
                )?;
            }
        }
        Self::put_unsub_in(&txn, &row.mail_id, &st)?;
        txn.commit()?;
        Ok(undone)
    }

    /// A marketing send reached the provider: the address counts toward 30-day reach, the list
    /// is one the project sends on, and the address's row remembers the From domain.
    pub(super) fn record_marketing_sent_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        project_id: &str,
        list: &str,
        recipients: &[String],
        sender_domain: &str,
        now: u64,
    ) -> Result<()> {
        let mut mk = Self::mk_or_create_in(txn, mail_id, project_id)?;
        for r in recipients {
            let key = unsub_key(mail_id, r);
            let prev = txn
                .open_table(MAIL_MK_REACH)?
                .get(key.as_str())?
                .and_then(|v| u64_le(v.value()));
            match prev {
                // Still counted: the sweep subtracts an address only when it removes its row,
                // and moving the row to `now` here means it never will for the old time.
                Some(t) => {
                    txn.open_table(MAIL_MK_REACH_BY_TIME)?
                        .remove(format!("{t:020}:{key}").as_str())?;
                }
                None => mk.reach_30d += 1,
            }
            txn.open_table(MAIL_MK_REACH)?
                .insert(key.as_str(), now.to_le_bytes().as_slice())?;
            txn.open_table(MAIL_MK_REACH_BY_TIME)?
                .insert(format!("{now:020}:{key}").as_str(), [].as_slice())?;
            if let Some(mut st) = Self::get_unsub_in(txn, mail_id, r)? {
                st.sender_domain = sender_domain.to_string();
                Self::put_unsub_in(txn, mail_id, &st)?;
            }
        }
        txn.open_table(MAIL_MK_LISTS)?.insert(
            format!("{mail_id}:{list}").as_str(),
            now.to_le_bytes().as_slice(),
        )?;
        Self::put_mk_in(txn, &mk)?;
        Ok(())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::unsub_headers;

    #[test]
    fn the_mailto_is_named_only_when_received() {
        let h = unsub_headers("tok", "mail.x.test", None);
        assert_eq!(h.list_unsubscribe, "<https://mail.x.test/u/tok>");
        assert_eq!(h.list_unsubscribe_post, "List-Unsubscribe=One-Click");
        let h = unsub_headers("tok", "mail.x.test", Some("m.x.test"));
        assert_eq!(
            h.list_unsubscribe,
            "<https://mail.x.test/u/tok>, <mailto:u-tok@unsub.m.x.test>"
        );
    }
}
