//! Object-store (S3) access keys, including the per-project binding key.

use super::*;

/// A tenant S3 access key for the object store. The `secret_key` is stored in
/// cleartext at rest (unlike argon2'd passwords) because SigV4 verification must
/// recompute the HMAC from it; the control db is already the trust root for all
/// tenant state. Bound to `project_id` so a signature resolves to exactly one
/// project's object-store root.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessKey {
    pub access_key_id: String,
    pub project_id: String,
    /// The tenant that minted the key. The object-store auth path re-checks this
    /// against the project's CURRENT owner (like the git-push token), so a key
    /// orphaned by a crash-interrupted teardown can't be inherited by a different
    /// tenant who later recreates the same-slug project. `#[serde(default)]` so a key
    /// written before this field existed deserializes (with empty tenant → fails the
    /// ownership check → safe).
    #[serde(default)]
    pub tenant_id: String,
    pub secret_key: String,
    /// Optional tenant-supplied label (e.g. "ci", "backups"); never authoritative.
    pub label: String,
    pub created_unix: u64,
}

impl Store {
    // -- Object-store access keys --

    /// Hard cap on the number of S3 access keys a single project may hold. Prevents
    /// unbounded index growth and limits the blast radius of a compromised tenant.
    pub const MAX_ACCESS_KEYS_PER_PROJECT: usize = 25;

    /// Count the access keys that exist for `project_id` using a bounded range scan
    /// over the `ACCESS_KEYS_BY_PROJECT` index.  Index keys are
    /// `"{project_id}:{akid}"`, so the half-open range
    /// `["{project_id}:" .. "{project_id};")`  (';' == ':' + 1) contains exactly
    /// this project's entries and nothing else.
    pub fn count_access_keys(&self, project_id: &str) -> Result<usize> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(ACCESS_KEYS_BY_PROJECT)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let count = index.range(lo.as_str()..hi.as_str())?.count();
        Ok(count)
    }

    /// Mint a new access key for `project_id`. Returns the full record INCLUDING the
    /// secret — the only time it's exposed (the caller shows it once). Writes the
    /// primary (`ACCESS_KEYS`) and per-project index (`ACCESS_KEYS_BY_PROJECT`) in a
    /// single txn so they can never diverge.
    ///
    /// Returns an error if the project already holds [`Self::MAX_ACCESS_KEYS_PER_PROJECT`]
    /// keys; the check and insert share a write txn so the count is exact.
    pub fn create_access_key(
        &self,
        project_id: &str,
        tenant_id: &str,
        label: &str,
    ) -> Result<AccessKey> {
        let key = AccessKey {
            access_key_id: auth::generate_access_key_id(),
            project_id: project_id.to_string(),
            tenant_id: tenant_id.to_string(),
            secret_key: auth::generate_secret_access_key(),
            label: label.to_string(),
            created_unix: auth::timestamp(),
        };
        let index_key = format!("{}:{}", project_id, key.access_key_id);
        let txn = self.db.begin_write()?;
        {
            let lo = format!("{project_id}:");
            let hi = format!("{project_id};");
            // Open the index once as mutable; check the cap then insert — same table
            // guard, so redb won't see a double-open.
            let mut index = txn.open_table(ACCESS_KEYS_BY_PROJECT)?;
            let current = index.range(lo.as_str()..hi.as_str())?.count();
            if current >= Self::MAX_ACCESS_KEYS_PER_PROJECT {
                return Err(anyhow::anyhow!(
                    "access key limit reached ({} per project)",
                    Self::MAX_ACCESS_KEYS_PER_PROJECT
                ));
            }

            let mut primary = txn.open_table(ACCESS_KEYS)?;
            // Astronomically unlikely, but never silently clobber a live key.
            if primary.get(key.access_key_id.as_str())?.is_some() {
                return Err(anyhow::anyhow!("access key id collision; retry"));
            }
            let data = serde_json::to_vec(&key)?;
            primary.insert(key.access_key_id.as_str(), data.as_slice())?;
            index.insert(index_key.as_str(), key.access_key_id.as_bytes())?;
        }
        txn.commit()?;
        Ok(key)
    }

    /// Stable access-key id for a project's PLATFORM-MANAGED own-bucket binding credential
    /// (the `jkbase:objectstore/store` function binding). Deterministic so each deploy
    /// OVERWRITES the same primary record (rotating the secret) instead of accumulating keys.
    pub fn binding_access_key_id(project_id: &str) -> String {
        format!("JKBND-{project_id}")
    }

    /// Mint (or rotate) the project's own-bucket binding credential. Unlike a user access
    /// key this is stored ONLY in the primary `ACCESS_KEYS` table, NOT the per-project index
    /// — so it is invisible to [`Self::list_access_keys`], never counts against the per-project
    /// cap, and is purged via the stable id on teardown. It is owner-bound (`tenant_id`) and
    /// re-minted with a fresh secret on every deploy; the SigV4 path resolves it via
    /// [`Self::lookup_access_key`] like any key and the object-store owner re-bind fail-closes
    /// an orphaned one. P0-OBJ-NO-STANDING-KEY (phase-1 form: a platform-managed,
    /// deploy-rotated, not-user-visible credential — never the user's own standing key).
    pub fn mint_binding_key(&self, project_id: &str, tenant_id: &str) -> Result<AccessKey> {
        let key = AccessKey {
            access_key_id: Self::binding_access_key_id(project_id),
            project_id: project_id.to_string(),
            tenant_id: tenant_id.to_string(),
            secret_key: auth::generate_secret_access_key(),
            label: "__binding".to_string(),
            created_unix: auth::timestamp(),
        };
        let txn = self.db.begin_write()?;
        {
            // Overwrite any prior binding key = rotation. Primary only (no index entry).
            let mut primary = txn.open_table(ACCESS_KEYS)?;
            let data = serde_json::to_vec(&key)?;
            primary.insert(key.access_key_id.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(key)
    }

    /// Resolve an access-key id to its full record (incl. project + secret). The
    /// O(1) lookup the object-store SigV4 path performs on every request. `None` if
    /// the key is unknown or was revoked.
    pub fn lookup_access_key(&self, access_key_id: &str) -> Result<Option<AccessKey>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(ACCESS_KEYS)?;
        match table.get(access_key_id)? {
            Some(v) => Ok(Some(serde_json::from_slice(v.value())?)),
            None => Ok(None),
        }
    }

    /// List a project's access keys (for the console / CLI). Secrets are included in
    /// the record but the API layer must NOT surface them after creation.
    ///
    /// Uses a bounded range scan over the index — O(keys-for-this-project), not
    /// O(all keys across all tenants).
    pub fn list_access_keys(&self, project_id: &str) -> Result<Vec<AccessKey>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(ACCESS_KEYS_BY_PROJECT)?;
        let primary = txn.open_table(ACCESS_KEYS)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for entry in index.range(lo.as_str()..hi.as_str())? {
            let (_k, v) = entry?;
            let akid = String::from_utf8_lossy(v.value()).into_owned();
            if let Some(rec) = primary.get(akid.as_str())? {
                out.push(serde_json::from_slice::<AccessKey>(rec.value())?);
            }
        }
        out.sort_by_key(|a| a.created_unix);
        Ok(out)
    }

    /// Revoke one access key. Scoped to `project_id` via the index compound key, so a
    /// tenant can't revoke another project's key by guessing its id. Returns whether
    /// it existed for this project.
    pub fn delete_access_key(&self, project_id: &str, access_key_id: &str) -> Result<bool> {
        let index_key = format!("{project_id}:{access_key_id}");
        let txn = self.db.begin_write()?;
        let existed = {
            let mut index = txn.open_table(ACCESS_KEYS_BY_PROJECT)?;
            // Only touch the primary record if the key really belongs to this project.
            let owned = index.remove(index_key.as_str())?.is_some();
            if owned {
                let mut primary = txn.open_table(ACCESS_KEYS)?;
                primary.remove(access_key_id)?;
            }
            owned
        };
        txn.commit()?;
        Ok(existed)
    }

    /// Revoke ALL of a project's access keys (project teardown). Mirrors
    /// [`Self::delete_all_secrets`]: collect-then-delete (redb forbids mutating a
    /// table mid-iteration). Without this, a recreated project of the same slug could
    /// inherit a prior tenant's keys — a cross-tenant object-store breach.
    ///
    /// Uses a bounded range scan — O(keys-for-this-project), not O(all keys).
    pub fn delete_all_access_keys(&self, project_id: &str) -> Result<usize> {
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let txn = self.db.begin_write()?;
        let mut removed = 0usize;
        {
            let mut index = txn.open_table(ACCESS_KEYS_BY_PROJECT)?;
            // Collect first: redb forbids mutating a table while its iterator is live.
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
            let mut primary = txn.open_table(ACCESS_KEYS)?;
            for (index_key, akid) in entries {
                index.remove(index_key.as_str())?;
                if primary.remove(akid.as_str())?.is_some() {
                    removed += 1;
                }
            }
            // The platform-managed binding key lives outside the index — purge it by its
            // stable id so a recreated same-slug project never inherits it (the owner re-bind
            // is the backstop, but don't leave a stale credential behind).
            if primary
                .remove(Self::binding_access_key_id(project_id).as_str())?
                .is_some()
            {
                removed += 1;
            }
        }
        txn.commit()?;
        Ok(removed)
    }
}
