//! Finding an API token by its SHA-256 fingerprint ([`API_TOKENS_BY_FINGERPRINT`]). A token is 256
//! random bits ([`auth::generate_token`]), so a plain hash of it says nothing about it.
//!
//! **The row in [`API_TOKENS`] decides, the index only finds it.** A token works while its row and
//! its tenant's are there. Whatever removes a row removes its entry in the same transaction, and an
//! entry left by a server from before the index leads to no row. Ids are random and never reused.
//!
//! **Older servers.** Every row keeps its Argon2 hash and has the form it always had: a server from
//! before the index accepts every token this one made or indexed, and never opens the index. What it
//! made or ended meanwhile is put right at the next open ([`reconcile`]).
//!
//! **Old tokens**: those with no entry, which only an Argon2 check of each can find
//! ([`Store::authenticate_old_token`]). The first use adds the entry. Which they are is kept in
//! memory, so that once there are none, or for a caller that isn't let through to them, a token
//! that is not in the index costs one lookup. Only the open can add to them: whatever makes a token
//! here indexes it.

use super::token_replace::TokenRow;
use super::*;
use crate::auth::NewApiToken;
use std::collections::BTreeSet;
use std::sync::Mutex;

/// The ids of the old tokens.
#[derive(Clone, Default)]
pub(super) struct OldTokens(Arc<Mutex<BTreeSet<String>>>);

impl OldTokens {
    fn ids(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn count(&self) -> usize {
        self.ids().len()
    }

    /// `ids` are indexed or gone. Call it once that is committed, never before: a reader that finds
    /// a token neither here nor in the index refuses it.
    pub(super) fn forget<'a>(&self, ids: impl IntoIterator<Item = &'a str>) {
        let mut old = self.ids();
        let had = old.len();
        for id in ids {
            old.remove(id);
        }
        if old.len() < had {
            tracing::info!(
                left = old.len(),
                "an API token without a fingerprint got one or ended"
            );
        }
    }
}

/// Drop the entries whose token is gone, and find the tokens that have none.
pub(super) fn reconcile(txn: &redb::WriteTransaction) -> Result<OldTokens> {
    let mut old = BTreeSet::new();
    for row in txn.open_table(API_TOKENS)?.iter()? {
        old.insert(row?.0.value().to_string());
    }
    let mut indexed = BTreeSet::new();
    txn.open_table(API_TOKENS_BY_FINGERPRINT)?.retain(|_, id| {
        let id = std::str::from_utf8(id).ok().filter(|id| old.contains(*id));
        indexed.extend(id.map(str::to_string));
        id.is_some()
    })?;
    old.retain(|id| !indexed.contains(id));
    Ok(OldTokens(Arc::new(Mutex::new(old))))
}

/// Write the new token `row`, whose fingerprint is `fingerprint`.
pub(super) fn insert_in(
    txn: &redb::WriteTransaction,
    row: &TokenRow,
    fingerprint: &str,
) -> Result<()> {
    let id = row.token.id.as_str();
    txn.open_table(API_TOKENS)?
        .insert(id, serde_json::to_vec(row)?.as_slice())?;
    index_in(txn, id, fingerprint)
}

pub(super) fn index_in(txn: &redb::WriteTransaction, id: &str, fingerprint: &str) -> Result<()> {
    txn.open_table(API_TOKENS_BY_FINGERPRINT)?
        .insert(fingerprint, id.as_bytes())?;
    Ok(())
}

/// End the token `id`. The caller [forgets](OldTokens::forget) it after the commit.
pub(super) fn remove_in(txn: &redb::WriteTransaction, id: &str) -> Result<()> {
    txn.open_table(API_TOKENS)?.remove(id)?;
    // The row doesn't say its fingerprint, as an older server would drop that from it. Tokens end
    // rarely enough to look through the index.
    txn.open_table(API_TOKENS_BY_FINGERPRINT)?
        .retain(|_, of| of != id.as_bytes())?;
    Ok(())
}

pub(super) fn tenant_in(txn: &impl txn::ReadTxn, id: &str) -> Result<Option<Tenant>> {
    let row = txn.read_table(TENANTS)?;
    let row = row.get(id)?;
    Ok(row.map(|t| serde_json::from_slice(t.value())).transpose()?)
}

impl Store {
    pub fn add_api_token(&self, new: &NewApiToken) -> Result<()> {
        let txn = self.db.begin_write()?;
        insert_in(&txn, &TokenRow::of(new), &new.fingerprint())?;
        txn.commit()
    }

    /// Whose token `raw_token` is, and the token's id, if its fingerprint is known. The first use
    /// of one that replaces another ends that other.
    pub(crate) fn find_api_token(&self, raw_token: &str) -> Result<Option<(Tenant, String)>> {
        let fingerprint = auth::token_fingerprint(raw_token);
        let (row, tenant) = {
            let txn = self.db.begin_read()?;
            let index = txn.open_table(API_TOKENS_BY_FINGERPRINT)?;
            let Some(id) = index.get(fingerprint.as_str())? else {
                return Ok(None);
            };
            let rows = txn.open_table(API_TOKENS)?;
            let Some(row) = rows.get(std::str::from_utf8(id.value())?)? else {
                return Ok(None);
            };
            let row: TokenRow = serde_json::from_slice(row.value())?;
            let tenant = tenant_in(&txn, &row.token.tenant_id)?;
            (row, tenant)
        };
        let id = row.token.id;
        let tenant = match row.replaces {
            None => tenant,
            Some(_) => self.first_use(&id, None)?,
        };
        Ok(tenant.map(|t| (t, id)))
    }

    /// Whether any token is left that [`Store::find_api_token`] can't find. Ask **before** looking
    /// there: a token that gets its entry in between is then seen by one or the other.
    pub(crate) fn has_old_tokens(&self) -> bool {
        self.old_tokens.count() > 0
    }

    /// [`Store::find_api_token`], and if that finds none, an Argon2 check against each old token in
    /// turn. Slow: a request comes here through [`Store::sign_in`] alone. The one found gets its
    /// entry, so this happens once for each.
    pub(crate) fn authenticate_old_token(
        &self,
        raw_token: &str,
    ) -> Result<Option<(Tenant, String)>> {
        // In this order: see `has_old_tokens`.
        let old = self.old_tokens.ids().clone();
        if let Some(found) = self.find_api_token(raw_token)? {
            return Ok(Some(found));
        }
        // No transaction is held during the checks.
        let hashes = {
            let txn = self.db.begin_read()?;
            let rows = txn.open_table(API_TOKENS)?;
            let mut hashes = Vec::with_capacity(old.len());
            for id in old {
                if let Some(row) = rows.get(id.as_str())? {
                    let row: ApiToken = serde_json::from_slice(row.value())?;
                    hashes.push((id, row.token_hash));
                }
            }
            hashes
        };
        let Some((id, _)) = hashes
            .into_iter()
            .find(|(_, hash)| auth::verify_token(raw_token, hash))
        else {
            return Ok(None);
        };
        // It may have ended meanwhile.
        let tenant = self.first_use(&id, Some(&auth::token_fingerprint(raw_token)))?;
        Ok(tenant.map(|t| (t, id)))
    }

    /// Save a token as a server from before the index did: an old one. Tests that only need an
    /// account to sign in with use it too.
    #[cfg(any(test, feature = "test-support"))]
    pub fn save_api_token(&self, token: &ApiToken) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(API_TOKENS)?
            .insert(token.id.as_str(), serde_json::to_vec(token)?.as_slice())?;
        txn.commit()?;
        self.old_tokens.ids().insert(token.id.clone());
        Ok(())
    }
}
