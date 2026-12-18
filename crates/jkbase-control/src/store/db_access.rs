//! Managed-DB reach plane: owner-held access keys, the splice secret, the deployed
//! tier and the rhypedb admin token.

use super::*;

/// An owner-held credential for the managed-DB reach plane — the native-TCP ingress
/// sidecar (or a future TLS-capable `@rhypedb/client`) presents it in the connection
/// preamble. FORKED from the S3 [`AccessKey`] lifecycle but deliberately NOT the same
/// record:
/// - it lives in the separate `DB_ACCESS_KEYS` keyspace with a `JKBD` akid prefix
///   ([R2]) — an S3 `JKBA…` key can't resolve here and a DB key can't sign SigV4;
/// - it stores ONLY `token_fingerprint = sha256(secret)` ([R4]). The 240-bit secret is
///   returned once at mint and never persisted, so a control-db read yields no usable DB
///   credential, and verification is an O(1) lookup + const-time fingerprint compare —
///   no cleartext-at-rest (the SigV4 `secret_key` trap) and no argon2-per-connect (a
///   CPU-DoS amplifier on the attacker-reachable, reconnect-heavy reach endpoint).
///
/// Owner-bound via `tenant_id`, re-checked against the project's current owner on the
/// reach path so a key orphaned by a crash-interrupted teardown can't be inherited.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbAccessKey {
    pub access_key_id: String,
    pub project_id: String,
    /// The tenant that minted the key; re-checked against the project's current owner.
    /// `#[serde(default)]` so an older record deserializes (empty tenant → fails the
    /// ownership re-bind → safe).
    #[serde(default)]
    pub tenant_id: String,
    /// SHA-256 (hex) of the secret. The plaintext is shown once at mint and never stored.
    pub token_fingerprint: String,
    /// Optional owner-supplied label (e.g. "ci", "prod-app"); never authoritative.
    pub label: String,
    pub created_unix: u64,
}

impl DbAccessKey {
    /// Const-time check that `presented_secret` matches this key's stored fingerprint.
    /// The reach-plane edge calls this after an O(1) [`Store::lookup_db_access_key`].
    pub fn verify_secret(&self, presented_secret: &str) -> bool {
        auth::fingerprint_eq(presented_secret, &self.token_fingerprint)
    }
}

impl Store {
    // -- Managed-DB reach-plane access keys (owner-held; see [`DbAccessKey`]) --

    /// Hard cap on DB access keys per project (mirrors [`Self::MAX_ACCESS_KEYS_PER_PROJECT`]):
    /// bounds index growth and a compromised owner's blast radius.
    pub const MAX_DB_ACCESS_KEYS_PER_PROJECT: usize = 25;

    /// Count a project's DB access keys via a bounded range scan over the index.
    pub fn count_db_access_keys(&self, project_id: &str) -> Result<usize> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(DB_ACCESS_KEYS_BY_PROJECT)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let count = index.range(lo.as_str()..hi.as_str())?.count();
        Ok(count)
    }

    /// Mint a DB access key for `project_id`. Returns `(record, secret)` — the 240-bit
    /// plaintext `secret` is exposed ONLY here (the caller shows it once); the record
    /// persists just its sha256 fingerprint ([R4]). Primary + per-project index written in
    /// one txn (cap check shares it, so the count is exact). Errs at the per-project cap or
    /// on the astronomically unlikely id collision.
    pub fn create_db_access_key(
        &self,
        project_id: &str,
        tenant_id: &str,
        label: &str,
    ) -> Result<(DbAccessKey, String)> {
        let secret = auth::generate_db_secret();
        let key = DbAccessKey {
            access_key_id: auth::generate_db_access_key_id(),
            project_id: project_id.to_string(),
            tenant_id: tenant_id.to_string(),
            token_fingerprint: auth::token_fingerprint(&secret),
            label: label.to_string(),
            created_unix: auth::timestamp(),
        };
        let index_key = format!("{}:{}", project_id, key.access_key_id);
        let txn = self.db.begin_write()?;
        {
            let lo = format!("{project_id}:");
            let hi = format!("{project_id};");
            let mut index = txn.open_table(DB_ACCESS_KEYS_BY_PROJECT)?;
            let current = index.range(lo.as_str()..hi.as_str())?.count();
            if current >= Self::MAX_DB_ACCESS_KEYS_PER_PROJECT {
                return Err(anyhow::anyhow!(
                    "db access key limit reached ({} per project)",
                    Self::MAX_DB_ACCESS_KEYS_PER_PROJECT
                ));
            }
            let mut primary = txn.open_table(DB_ACCESS_KEYS)?;
            if primary.get(key.access_key_id.as_str())?.is_some() {
                return Err(anyhow::anyhow!("db access key id collision; retry"));
            }
            let data = serde_json::to_vec(&key)?;
            primary.insert(key.access_key_id.as_str(), data.as_slice())?;
            index.insert(index_key.as_str(), key.access_key_id.as_bytes())?;
        }
        txn.commit()?;
        Ok((key, secret))
    }

    /// Resolve a DB access-key id to its record — the O(1) lookup the reach-plane edge
    /// performs per connection. `None` if unknown/revoked. Consults ONLY the DB keyspace,
    /// so an S3 `JKBA…` id will not resolve here ([R2]).
    pub fn lookup_db_access_key(&self, access_key_id: &str) -> Result<Option<DbAccessKey>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(DB_ACCESS_KEYS)?;
        match table.get(access_key_id)? {
            Some(v) => Ok(Some(serde_json::from_slice(v.value())?)),
            None => Ok(None),
        }
    }

    /// List a project's DB access keys (console / CLI). Bounded range scan over the index;
    /// records carry only fingerprints, so there is no secret to leak.
    pub fn list_db_access_keys(&self, project_id: &str) -> Result<Vec<DbAccessKey>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(DB_ACCESS_KEYS_BY_PROJECT)?;
        let primary = txn.open_table(DB_ACCESS_KEYS)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for entry in index.range(lo.as_str()..hi.as_str())? {
            let (_k, v) = entry?;
            let akid = String::from_utf8_lossy(v.value()).into_owned();
            if let Some(rec) = primary.get(akid.as_str())? {
                out.push(serde_json::from_slice::<DbAccessKey>(rec.value())?);
            }
        }
        out.sort_by_key(|a| a.created_unix);
        Ok(out)
    }

    /// Revoke one DB access key, scoped to `project_id` via the index compound key (a
    /// tenant can't revoke another project's key by guessing its id). Returns whether it
    /// existed for this project. NB [R5]: tearing down LIVE relays on revoke is the
    /// reach-plane edge's job; this removes only the credential record.
    pub fn delete_db_access_key(&self, project_id: &str, access_key_id: &str) -> Result<bool> {
        let index_key = format!("{project_id}:{access_key_id}");
        let txn = self.db.begin_write()?;
        let existed = {
            let mut index = txn.open_table(DB_ACCESS_KEYS_BY_PROJECT)?;
            let owned = index.remove(index_key.as_str())?.is_some();
            if owned {
                let mut primary = txn.open_table(DB_ACCESS_KEYS)?;
                primary.remove(access_key_id)?;
            }
            owned
        };
        txn.commit()?;
        Ok(existed)
    }

    /// Revoke ALL of a project's DB access keys (project teardown). Mirrors
    /// [`Self::delete_all_access_keys`] (collect-then-delete; redb forbids mutating a table
    /// mid-iteration). Without this, a recreated same-slug project could inherit a prior
    /// tenant's DB credential.
    pub fn delete_all_db_access_keys(&self, project_id: &str) -> Result<usize> {
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let txn = self.db.begin_write()?;
        let mut removed = 0usize;
        {
            let mut index = txn.open_table(DB_ACCESS_KEYS_BY_PROJECT)?;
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
            let mut primary = txn.open_table(DB_ACCESS_KEYS)?;
            for (index_key, akid) in entries {
                index.remove(index_key.as_str())?;
                if primary.remove(akid.as_str())?.is_some() {
                    removed += 1;
                }
            }
        }
        txn.commit()?;
        Ok(removed)
    }

    // -- Managed-DB reach-plane splice secret ([R3]) --

    /// Mint (rotate) a project's splice secret: generate a fresh value, persist it, and
    /// return it so the SAME value can be baked into the per-VM metadata image in the
    /// same deploy. Mirrors [`Self::mint_binding_key`].
    pub fn mint_db_splice_secret(&self, project_id: &str) -> Result<String> {
        let secret = auth::generate_splice_secret();
        self.set_db_splice_secret(project_id, &secret)?;
        Ok(secret)
    }

    /// Set (overwrite) a project's host→agent splice secret. Called at deploy with the
    /// SAME value baked into the per-VM metadata image, so edge and agent agree.
    pub fn set_db_splice_secret(&self, project_id: &str, secret: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DB_SPLICE)?;
            table.insert(project_id, secret.as_bytes())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// The project's current splice secret, or `None` if it has no managed DB / none set.
    /// The edge presents this on the `/_jkbase/db` upgrade; a `None` (or a mismatch with
    /// the agent's baked copy) makes the splice fail closed — never open.
    pub fn get_db_splice_secret(&self, project_id: &str) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(DB_SPLICE)?;
        match table.get(project_id)? {
            Some(v) => Ok(Some(String::from_utf8_lossy(v.value()).into_owned())),
            None => Ok(None),
        }
    }

    /// Drop a project's splice secret (teardown), so a recreated same-slug project can't
    /// inherit it.
    pub fn delete_db_splice_secret(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DB_SPLICE)?;
            table.remove(project_id)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Record the managed-DB tier (`"colocated"` | `"dedicated"`) a deploy just committed, so the
    /// NEXT deploy can detect an in-place tier flip. See [`DB_DEPLOYED_TIER`]. The same
    /// transaction mints the database's incarnation if it has none (see `db_incarnation`): this
    /// is where a managed DB comes into being.
    pub fn set_deployed_tier(&self, project_id: &str, tier: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DB_DEPLOYED_TIER)?;
            table.insert(project_id, tier.as_bytes())?;
        }
        db_incarnation::ensure_in(&txn, project_id)?;
        txn.commit()?;
        Ok(())
    }

    /// The tier the project last committed a managed DB at, or `None` (never had one / pre-P2).
    pub fn get_deployed_tier(&self, project_id: &str) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(DB_DEPLOYED_TIER)?;
        match table.get(project_id)? {
            Some(v) => Ok(Some(String::from_utf8_lossy(v.value()).into_owned())),
            None => Ok(None),
        }
    }

    /// Drop a project's recorded tier (teardown), so a recreated same-slug project starts fresh.
    pub fn delete_deployed_tier(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DB_DEPLOYED_TIER)?;
            table.remove(project_id)?;
        }
        txn.commit()?;
        Ok(())
    }

    // -- Managed-DB rhypedb admin token ([RB1]) --

    /// Mint (rotate) a project's rhypedb admin token: fresh value, persisted, and returned so
    /// the SAME value can be baked into the per-VM metadata image in the same deploy. Mirrors
    /// [`Self::mint_db_splice_secret`].
    pub fn mint_db_admin_token(&self, project_id: &str) -> Result<String> {
        let token = auth::generate_rhypedb_admin_token();
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DB_ADMIN_TOKEN)?;
            table.insert(project_id, token.as_bytes())?;
        }
        txn.commit()?;
        Ok(token)
    }

    /// The project's current rhypedb admin token, or `None` if it has no managed DB / none
    /// set. The backup executor presents this as `Authorization: Bearer` when it drives the
    /// agent's backup pull; `None` ⇒ backups fail closed (never a plaintext admin call).
    pub fn get_db_admin_token(&self, project_id: &str) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(DB_ADMIN_TOKEN)?;
        match table.get(project_id)? {
            Some(v) => Ok(Some(String::from_utf8_lossy(v.value()).into_owned())),
            None => Ok(None),
        }
    }

    /// Drop a project's admin token (teardown), so a recreated same-slug project can't inherit
    /// it (and a leaked token is dead once the project is gone).
    pub fn delete_db_admin_token(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DB_ADMIN_TOKEN)?;
            table.remove(project_id)?;
        }
        txn.commit()?;
        Ok(())
    }
}
