//! Managed mail (M1): project mail keys — the `jkmk_` bearer an app presents to the send API
//! (`mail.{domain}/v1/send`, M2) or as SMTP `AUTH PLAIN` on the VM gateway (M3).
//!
//! Stored like jkbase-Auth issuer keys: only the secret's sha256 fingerprint is kept (the send path
//! never needs to recompute anything with the plaintext), the primary table is keyed by that
//! fingerprint so the lookup IS the credential check, and each record is `tenant_id`-bound so the
//! send path can re-check the project's current owner — a key orphaned by an interrupted teardown
//! can't be inherited by a recreated same-slug project. A keyspace of its own (table + prefix).

use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailKey {
    /// Public, non-secret handle for list/revoke (`JKMK` + hex).
    pub key_id: String,
    pub project_id: String,
    #[serde(default)]
    pub tenant_id: String,
    /// SHA-256 (hex) of the secret, which is shown once at creation and never stored.
    pub token_fingerprint: String,
    pub label: String,
    pub created_unix: u64,
}

impl MailKey {
    /// Const-time check that `presented_secret` matches the stored fingerprint.
    pub fn verify_secret(&self, presented_secret: &str) -> bool {
        auth::fingerprint_eq(presented_secret, &self.token_fingerprint)
    }
}

/// Who a key sends for ([`Store::mail_key_sender`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySender {
    pub tenant_id: String,
    pub project_id: String,
}

/// Outcome of [`Store::create_mail_key`].
pub enum MailKeyCreate {
    /// The record and the plaintext secret (which exists only here).
    Created(MailKey, String),
    /// The project is gone or no longer the caller's.
    ProjectGone,
    /// [`Store::MAX_MAIL_KEYS_PER_PROJECT`] reached.
    LimitReached,
}

impl Store {
    /// Mail keys per project: bounds index growth and a compromised owner's blast radius.
    pub const MAX_MAIL_KEYS_PER_PROJECT: usize = 25;

    /// Mint a mail key for `project_id`. Returns `(record, secret)`; the 256-bit `jkmk_` plaintext
    /// exists only in this return value. The project's ownership is re-checked in the same txn as
    /// the write, so a create racing a delete (and a re-registration of the slug) can't leave a key
    /// on someone else's project.
    pub fn create_mail_key(
        &self,
        project_id: &str,
        tenant_id: &str,
        label: &str,
    ) -> Result<MailKeyCreate> {
        let secret = auth::generate_mail_key();
        let key = MailKey {
            key_id: auth::generate_mail_key_id(),
            project_id: project_id.to_string(),
            tenant_id: tenant_id.to_string(),
            token_fingerprint: auth::token_fingerprint(&secret),
            label: label.to_string(),
            created_unix: auth::timestamp(),
        };
        let index_key = format!("{project_id}:{}", key.key_id);
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(MailKeyCreate::ProjectGone);
        }
        {
            let lo = format!("{project_id}:");
            let hi = format!("{project_id};");
            let mut index = txn.open_table(MAIL_KEYS_BY_PROJECT)?;
            if index.range(lo.as_str()..hi.as_str())?.count() >= Self::MAX_MAIL_KEYS_PER_PROJECT {
                return Ok(MailKeyCreate::LimitReached);
            }
            let mut primary = txn.open_table(MAIL_KEYS)?;
            anyhow::ensure!(
                primary.get(key.token_fingerprint.as_str())?.is_none(),
                "mail key collision; retry"
            );
            primary.insert(key.token_fingerprint.as_str(), serde_json::to_vec(&key)?.as_slice())?;
            index.insert(index_key.as_str(), key.token_fingerprint.as_bytes())?;
        }
        txn.commit()?;
        Ok(MailKeyCreate::Created(key, secret))
    }

    /// Resolve a presented `jkmk_` secret (M2's send path). `None` if unknown or revoked. The caller
    /// must still re-bind the record to the project's current owner.
    pub fn lookup_mail_key_by_secret(&self, secret: &str) -> Result<Option<MailKey>> {
        let fp = auth::token_fingerprint(secret);
        let txn = self.db.begin_read()?;
        match txn.open_table(MAIL_KEYS)?.get(fp.as_str())? {
            Some(v) => Ok(Some(serde_json::from_slice(v.value())?)),
            None => Ok(None),
        }
    }

    /// Who a presented secret sends for, if it can send **right now**: the key is live, its
    /// project still belongs to the tenant that minted it (the re-bind `authorize_mail_send`
    /// does), outbound is approved (D11) and provisioned for a stream that isn't paused, nothing
    /// is paused platform-wide or for the project, and the project isn't blocked for bandwidth.
    /// One read transaction: the edge asks this before it reads a send's body
    /// (`mail_edge::KeyRequest`), and charges what the body holds to the tenant named here. A key
    /// whose project can't send gets `None`, so minting keys on unapproved or paused projects
    /// buys no edge memory or connections. Only admission: `authorize_mail_send` stays the gate.
    pub fn mail_key_sender(&self, secret: &str) -> Result<Option<KeySender>> {
        use super::mail_sends::decode;
        let fp = auth::token_fingerprint(secret);
        let txn = self.db.begin_read()?;
        let key: MailKey = match txn.open_table(MAIL_KEYS)?.get(fp.as_str())? {
            Some(v) => decode(v.value())?,
            None => return Ok(None),
        };
        if !key.verify_secret(secret) {
            return Ok(None);
        }
        let owned = match txn.open_table(PROJECTS)?.get(key.project_id.as_str())? {
            Some(v) => decode::<Project>(v.value())?.tenant_id.as_deref() == Some(&key.tenant_id),
            None => false,
        };
        if !owned || !Self::can_send_now_in(&txn, &key.tenant_id, &key.project_id)? {
            return Ok(None);
        }
        Ok(Some(KeySender {
            tenant_id: key.tenant_id,
            project_id: key.project_id,
        }))
    }

    /// Whether `project_id` (owned by `tenant_id`) can send right now: outbound approved (D11)
    /// and bound to that tenant, provisioned for a stream an app can use that isn't paused, nothing
    /// paused for the project or platform-wide, and no bandwidth block. Shared by the key and gateway
    /// admission checks, so a VM's submission is admitted on exactly a key's terms.
    pub(super) fn can_send_now_in(
        txn: &redb::ReadTransaction,
        tenant_id: &str,
        project_id: &str,
    ) -> Result<bool> {
        use super::mail_sends::decode;
        use jkbase_common::mail_edge::Stream;
        let outbound = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            project_id,
        )?;
        let Some(outbound) =
            outbound.filter(|o| o.approved() && o.tenant_id == tenant_id && o.paused.is_none())
        else {
            return Ok(false);
        };
        if let Some(v) = txn.open_table(MAIL_GLOBAL)?.get("outbound")?
            && decode::<GlobalOutbound>(v.value())?.paused.is_some()
        {
            return Ok(false);
        }
        let prov = match txn.open_table(MAIL_PROVISIONED)?.get(outbound.mail_id.as_str())? {
            Some(v) => decode::<MailProvisioned>(v.value())?,
            None => return Ok(false),
        };
        let ready = prov.project_id == project_id
            && prov
                .streams
                .iter()
                .any(|s| *s != Stream::Personal && outbound.pause_for(*s).is_none());
        if !ready {
            return Ok(false);
        }
        if let Some(v) = txn.open_table(QUOTA_STATUS)?.get(project_id)?
            && decode::<QuotaStatus>(v.value())?.bandwidth_blocked
        {
            return Ok(false);
        }
        Ok(true)
    }

    /// A project's mail keys (ids, labels, times — there is no secret to leak).
    pub fn list_mail_keys(&self, project_id: &str) -> Result<Vec<MailKey>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(MAIL_KEYS_BY_PROJECT)?;
        let primary = txn.open_table(MAIL_KEYS)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for entry in index.range(lo.as_str()..hi.as_str())? {
            let (_k, v) = entry?;
            let fp = String::from_utf8_lossy(v.value()).into_owned();
            if let Some(rec) = primary.get(fp.as_str())? {
                out.push(serde_json::from_slice::<MailKey>(rec.value())?);
            }
        }
        out.sort_by_key(|k| k.created_unix);
        Ok(out)
    }

    /// Revoke one key, addressed through the project's index (a tenant can't revoke another
    /// project's key by guessing its id). Returns whether it existed for this project.
    pub fn delete_mail_key(&self, project_id: &str, key_id: &str) -> Result<bool> {
        let index_key = format!("{project_id}:{key_id}");
        let txn = self.db.begin_write()?;
        let existed = {
            let mut index = txn.open_table(MAIL_KEYS_BY_PROJECT)?;
            match index.remove(index_key.as_str())? {
                Some(guard) => {
                    let fp = String::from_utf8_lossy(guard.value()).into_owned();
                    txn.open_table(MAIL_KEYS)?.remove(fp.as_str())?;
                    true
                }
                None => false,
            }
        };
        txn.commit()?;
        Ok(existed)
    }

    /// Revoke all of a project's mail keys (teardown). Returns how many.
    pub fn delete_all_mail_keys(&self, project_id: &str) -> Result<usize> {
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let txn = self.db.begin_write()?;
        let mut removed = 0usize;
        {
            let mut index = txn.open_table(MAIL_KEYS_BY_PROJECT)?;
            let entries: Vec<(String, String)> = index
                .range(lo.as_str()..hi.as_str())?
                .filter_map(|e| e.ok())
                .map(|(k, v)| (k.value().to_string(), String::from_utf8_lossy(v.value()).into_owned()))
                .collect();
            let mut primary = txn.open_table(MAIL_KEYS)?;
            for (index_key, fp) in entries {
                index.remove(index_key.as_str())?;
                if primary.remove(fp.as_str())?.is_some() {
                    removed += 1;
                }
            }
        }
        txn.commit()?;
        Ok(removed)
    }
}
