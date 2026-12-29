//! Replacing an API token: a new one takes the place of the one that asked for it.
//!
//! The old token ends when the new one is **first used**, in one transaction, not when the new one
//! is made. So there is no moment when neither works, and a client that never got the answer, or
//! couldn't save it, still has a working token and asks again. A token has at most one replacement
//! waiting: asking again drops the earlier one, which nobody may ever have received.
//!
//! Only the token replaced ends. The tenant's others, one per device or CI job, are left alone.

use super::*;

/// A row of [`API_TOKENS`]: the token, and what later servers added to it. Those keys are absent
/// when there is nothing to say; a server from before them ignores them, and drops them from a row it
/// writes again.
#[derive(Serialize, Deserialize)]
pub(super) struct TokenRow {
    #[serde(flatten)]
    pub(super) token: ApiToken,
    /// The id of the token that ends when this one is first used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) replaces: Option<String>,
    /// [`auth::token_fingerprint`]; none on an old token ([`api_tokens`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) fingerprint: Option<String>,
}

impl TokenRow {
    pub(super) fn of(new: &auth::NewApiToken) -> Self {
        Self {
            token: new.token.clone(),
            replaces: None,
            fingerprint: Some(new.fingerprint()),
        }
    }
}

impl Store {
    /// Make `raw_token` ([`auth::generate_token`]) a token that replaces the token `old_id`, whose
    /// name it takes; the old one works until the new one is used. `false`, and nothing made, if the
    /// old one has ended.
    pub fn replace_api_token(&self, old_id: &str, raw_token: &str) -> Result<bool> {
        let token_hash = auth::hash_token(raw_token)?;
        let fingerprint = auth::token_fingerprint(raw_token);
        let id = auth::generate_id();
        let txn = self.db.begin_write()?;
        let mut waiting = Vec::new();
        {
            let mut table = txn.open_table(API_TOKENS)?;
            let Some(old) = table
                .get(old_id)?
                .map(|row| serde_json::from_slice::<ApiToken>(row.value()))
                .transpose()?
            else {
                return Ok(false);
            };
            for row in table.iter()? {
                let row: TokenRow = serde_json::from_slice(row?.1.value())?;
                if row.replaces.as_deref() == Some(old_id) {
                    waiting.push(row.token.id);
                }
            }
            for id in &waiting {
                table.remove(id.as_str())?;
            }
            drop(table);
            let new = TokenRow {
                token: ApiToken {
                    id: id.clone(),
                    token_hash,
                    created_at: auth::timestamp(),
                    ..old
                },
                replaces: Some(old_id.to_string()),
                fingerprint: Some(fingerprint.clone()),
            };
            api_tokens::put_in(&txn, &new)?;
        }
        txn.commit()?;
        self.tokens.changed(Some((&id, &fingerprint)), &waiting);
        Ok(true)
    }

    /// The first use of the token `id`, which a request came with: end the one it replaces, and
    /// give it `fingerprint` if it is an old token. Its tenant, or `None` if the token has
    /// ended since it was read (its replacement was asked for again, or used) or has no tenant.
    pub(super) fn first_use(&self, id: &str, fingerprint: Option<&str>) -> Result<Option<Tenant>> {
        let txn = self.db.begin_write()?;
        let Some(mut row) = txn
            .open_table(API_TOKENS)?
            .get(id)?
            .map(|row| serde_json::from_slice::<TokenRow>(row.value()))
            .transpose()?
        else {
            return Ok(None);
        };
        let Some(tenant) = api_tokens::tenant_in(&txn, &row.token.tenant_id)? else {
            return Ok(None);
        };
        // `None`: it replaces none, or another request with this token came first.
        let ended = row.replaces.take();
        if let Some(old) = &ended {
            txn.open_table(API_TOKENS)?.remove(old.as_str())?;
        }
        if let Some(fingerprint) = fingerprint {
            row.fingerprint = Some(fingerprint.to_string());
        }
        if ended.is_some() || fingerprint.is_some() {
            api_tokens::put_in(&txn, &row)?;
        }
        txn.commit()?;
        self.tokens
            .changed(fingerprint.map(|f| (id, f)), ended.as_slice());
        Ok(Some(tenant))
    }
}
