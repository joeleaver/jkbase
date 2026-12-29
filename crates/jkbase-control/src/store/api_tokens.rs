//! Finding an API token by its SHA-256 fingerprint. A token is 256 random bits
//! ([`auth::generate_token`]), so a plain hash of it says nothing about it.
//!
//! **The row in [`API_TOKENS`] is all that is stored**, its fingerprint with it
//! ([`TokenRow::fingerprint`]). The index over them ([`Tokens`]) is made at the open and kept in
//! memory: it finds the row, and the row decides. A token works while its row and its tenant's are
//! there, whatever the index says. Ids are random and never reused.
//!
//! **Older servers.** Every row keeps its Argon2 hash, and a server from before fingerprints ignores
//! the key it doesn't know: it accepts every token this one made or used, and restores a copy this
//! one made. A row it made, or wrote again, has no fingerprint: an old token at the next open.
//!
//! **Old tokens**: those whose row has no fingerprint, which only an Argon2 check of each can find
//! ([`Store::authenticate_old_token`]). The first use adds it. Once there are none, or for a caller
//! that isn't let through to them, a token that is not in the index costs one lookup. Only the open
//! can add to them: whatever makes a token here gives it its fingerprint.

use super::token_replace::TokenRow;
use super::*;
use crate::auth::NewApiToken;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

/// Every token's id, by its fingerprint or among the old ones.
#[derive(Clone, Default)]
pub(super) struct Tokens(Arc<Mutex<Ids>>);

#[derive(Default)]
struct Ids {
    by_fingerprint: HashMap<String, String>,
    old: BTreeSet<String>,
}

impl Tokens {
    fn ids(&self) -> std::sync::MutexGuard<'_, Ids> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn count_old(&self) -> usize {
        self.ids().old.len()
    }

    /// `found` is a token and its fingerprint, `ended` are gone. Call it once that is committed,
    /// never before: a reader that finds a token neither by fingerprint nor among the old ones
    /// refuses it. Of two calls at once the later commit may come first, which can leave a
    /// fingerprint that leads to no row; that finds nothing, and is gone at the next open.
    pub(super) fn changed(&self, found: Option<(&str, &str)>, ended: &[String]) {
        let mut ids = self.ids();
        let had = ids.old.len();
        if let Some((id, fingerprint)) = found {
            ids.old.remove(id);
            ids.by_fingerprint
                .insert(fingerprint.to_string(), id.to_string());
        }
        if !ended.is_empty() {
            ids.old.retain(|id| !ended.contains(id));
            ids.by_fingerprint.retain(|_, id| !ended.contains(id));
        }
        if ids.old.len() < had {
            tracing::info!(
                left = ids.old.len(),
                "an API token without a fingerprint got one or ended"
            );
        }
    }

    #[cfg(test)]
    pub(super) fn by_fingerprint(&self) -> Vec<(String, String)> {
        self.ids().by_fingerprint.clone().into_iter().collect()
    }
}

/// The index over the rows.
pub(super) fn index(txn: &redb::WriteTransaction) -> Result<Tokens> {
    let mut ids = Ids::default();
    for row in txn.open_table(API_TOKENS)?.iter()? {
        let (id, row) = row?;
        let id = id.value().to_string();
        match serde_json::from_slice::<TokenRow>(row.value())?.fingerprint {
            Some(fingerprint) => _ = ids.by_fingerprint.insert(fingerprint, id),
            None => _ = ids.old.insert(id),
        }
    }
    Ok(Tokens(Arc::new(Mutex::new(ids))))
}

/// Write `row`. The caller tells the index ([`Tokens::changed`]) after the commit.
pub(super) fn put_in(txn: &redb::WriteTransaction, row: &TokenRow) -> Result<()> {
    txn.open_table(API_TOKENS)?
        .insert(row.token.id.as_str(), serde_json::to_vec(row)?.as_slice())?;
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
        put_in(&txn, &TokenRow::of(new))?;
        txn.commit()?;
        self.tokens
            .changed(Some((&new.token.id, &new.fingerprint())), &[]);
        Ok(())
    }

    /// Whose token `raw_token` is, and the token's id, if its fingerprint is known. The first use
    /// of one that replaces another ends that other.
    pub(crate) fn find_api_token(&self, raw_token: &str) -> Result<Option<(Tenant, String)>> {
        let fingerprint = auth::token_fingerprint(raw_token);
        let id = self.tokens.ids().by_fingerprint.get(&fingerprint).cloned();
        let Some(id) = id else {
            return Ok(None);
        };
        let (row, tenant) = {
            let txn = self.db.begin_read()?;
            let rows = txn.open_table(API_TOKENS)?;
            let Some(row) = rows.get(id.as_str())? else {
                return Ok(None);
            };
            let row: TokenRow = serde_json::from_slice(row.value())?;
            let tenant = tenant_in(&txn, &row.token.tenant_id)?;
            (row, tenant)
        };
        let tenant = match row.replaces {
            None => tenant,
            Some(_) => self.first_use(&id, None)?,
        };
        Ok(tenant.map(|t| (t, id)))
    }

    /// Whether any token is left that [`Store::find_api_token`] can't find. Ask **before** looking
    /// there: a token that gets its fingerprint in between is then seen by one or the other.
    pub(crate) fn has_old_tokens(&self) -> bool {
        self.tokens.count_old() > 0
    }

    /// [`Store::find_api_token`], and if that finds none, an Argon2 check against each old token in
    /// turn. Slow: a request comes here through [`Store::sign_in`] alone. The one found gets its
    /// fingerprint, so this happens once for each.
    pub(crate) fn authenticate_old_token(
        &self,
        raw_token: &str,
    ) -> Result<Option<(Tenant, String)>> {
        // In this order: see `has_old_tokens`.
        let old = self.tokens.ids().old.clone();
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

    /// Save a token as a server from before fingerprints did: an old one. Tests that only need an
    /// account to sign in with use it too.
    #[cfg(any(test, feature = "test-support"))]
    pub fn save_api_token(&self, token: &ApiToken) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(API_TOKENS)?
            .insert(token.id.as_str(), serde_json::to_vec(token)?.as_slice())?;
        txn.commit()?;
        self.tokens.ids().old.insert(token.id.clone());
        Ok(())
    }
}
