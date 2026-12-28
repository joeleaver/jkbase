//! Replacing an API token: a new one takes the place of the one that asked for it.
//!
//! The old token ends when the new one is **first used**, in one transaction, not when the new one
//! is made. So there is no moment when neither works, and a client that never got the answer, or
//! couldn't save it, still has a working token and asks again. A token has at most one replacement
//! waiting: asking again drops the earlier one, which nobody may ever have received.
//!
//! Only the token replaced ends. The tenant's others, one per device or CI job, are left alone.

use super::*;

/// A row of [`API_TOKENS`]: the token, and which one it is waiting to replace. The key is absent on
/// a token that replaces none; a server from before it ignores it.
#[derive(Serialize, Deserialize)]
pub(super) struct TokenRow {
    #[serde(flatten)]
    pub(super) token: ApiToken,
    /// The id of the token that ends when this one is first used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) replaces: Option<String>,
}

impl Store {
    /// Make a token with `token_hash` to replace the token `old_id`, whose name it takes; the old
    /// one works until the new one is used. `false`, and nothing made, if the old one has ended.
    pub fn replace_api_token(&self, old_id: &str, token_hash: String) -> Result<bool> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(API_TOKENS)?;
            let Some(old) = table
                .get(old_id)?
                .map(|row| serde_json::from_slice::<ApiToken>(row.value()))
                .transpose()?
            else {
                return Ok(false);
            };
            let mut waiting = Vec::new();
            for row in table.iter()? {
                let row: TokenRow = serde_json::from_slice(row?.1.value())?;
                if row.replaces.as_deref() == Some(old_id) {
                    waiting.push(row.token.id);
                }
            }
            for id in waiting {
                table.remove(id.as_str())?;
            }
            let new = TokenRow {
                token: ApiToken {
                    id: auth::generate_id(),
                    token_hash,
                    created_at: auth::timestamp(),
                    ..old
                },
                replaces: Some(old_id.to_string()),
            };
            table.insert(new.token.id.as_str(), serde_json::to_vec(&new)?.as_slice())?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// The id of the token of `row`, which a request came with, having ended the one it replaces.
    /// `None` if it has ended itself since the row was read.
    pub(super) fn admit(&self, row: TokenRow) -> Result<Option<String>> {
        let admitted = row.replaces.is_none() || self.take_over(&row.token.id)?;
        Ok(admitted.then_some(row.token.id))
    }

    /// The first use of the token `id`: end the one it replaces. `false` if `id` has ended itself
    /// since it was read, because its replacement was asked for again.
    fn take_over(&self, id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(API_TOKENS)?;
            let Some(mut row) = table
                .get(id)?
                .map(|row| serde_json::from_slice::<TokenRow>(row.value()))
                .transpose()?
            else {
                return Ok(false);
            };
            // `None`: another request with this token came first.
            if let Some(old) = row.replaces.take() {
                table.remove(old.as_str())?;
                table.insert(id, serde_json::to_vec(&row)?.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(true)
    }
}
