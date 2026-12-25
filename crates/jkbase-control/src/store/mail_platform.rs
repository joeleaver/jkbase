//! Managed mail (M2b): jkbase's own sending identity for re-subscribe confirmations (design
//! §4(l)), `unsub.{suffix}`. One per platform: the DNS reconciler creates its DKIM key and
//! publishes its records (DKIM, custom MAIL FROM `bounce.unsub.{suffix}`, and the mailto MX); the
//! provisioner registers it with the provider and associates it with every project's marketing
//! tenant, so a confirmation is sent, and counted, on that project's own tenant.
//!
//! Its private key is host-only, like a tenant domain's (P0-MAIL-8).

use super::*;
use crate::mail::dkim::DkimKey;

const PLATFORM_KEY: &str = "platform_identity";

/// The confirmation identity's local part's domain is `unsub.` + the mail suffix.
pub fn platform_confirm_domain(mail_suffix: &str) -> String {
    format!("unsub.{mail_suffix}")
}

/// No `Debug`: it holds the private key.
#[derive(Clone, Serialize, Deserialize)]
pub struct PlatformMailIdentity {
    pub domain: String,
    pub key: DkimKey,
    /// The provider has the identity, signing with `key` (set by the provisioner).
    #[serde(default)]
    pub provider_ready: bool,
    /// The provider has the tenant that notices about held mail go through
    /// ([`super::mailbox_notices`]), and it may send as `domain`.
    #[serde(default)]
    pub notices_ready: bool,
}

impl Store {
    pub fn get_platform_mail_identity(&self) -> Result<Option<PlatformMailIdentity>> {
        let txn = self.db.begin_read()?;
        match txn.open_table(MAIL_GLOBAL)?.get(PLATFORM_KEY)? {
            Some(v) => Ok(Some(serde_json::from_slice(v.value())?)),
            None => Ok(None),
        }
    }

    /// Store `ident` unless one for the same domain is already there (first writer wins, so two
    /// racing passes can't swap the key under the provider). Returns the stored identity.
    pub fn put_platform_mail_identity_if_absent(
        &self,
        ident: PlatformMailIdentity,
    ) -> Result<PlatformMailIdentity> {
        let txn = self.db.begin_write()?;
        let existing: Option<PlatformMailIdentity> =
            match txn.open_table(MAIL_GLOBAL)?.get(PLATFORM_KEY)? {
                Some(v) => Some(serde_json::from_slice(v.value())?),
                None => None,
            };
        if let Some(e) = existing.filter(|e| e.domain == ident.domain) {
            return Ok(e);
        }
        txn.open_table(MAIL_GLOBAL)?
            .insert(PLATFORM_KEY, serde_json::to_vec(&ident)?.as_slice())?;
        txn.commit()?;
        Ok(ident)
    }

    /// The provisioner registered the identity with this key.
    pub fn mark_platform_mail_identity_ready(&self, public_spki_b64: &str) -> Result<()> {
        self.mark_platform_identity(public_spki_b64, |e| e.provider_ready = true)
    }

    /// The provisioner made the notices' tenant, for the identity with this key.
    pub fn mark_mailbox_notices_ready(&self, public_spki_b64: &str) -> Result<()> {
        self.mark_platform_identity(public_spki_b64, |e| e.notices_ready = true)
    }

    fn mark_platform_identity(
        &self,
        public_spki_b64: &str,
        mark: impl FnOnce(&mut PlatformMailIdentity),
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        let existing: Option<PlatformMailIdentity> =
            match txn.open_table(MAIL_GLOBAL)?.get(PLATFORM_KEY)? {
                Some(v) => Some(serde_json::from_slice(v.value())?),
                None => None,
            };
        if let Some(mut e) = existing.filter(|e| e.key.public_spki_b64 == public_spki_b64) {
            mark(&mut e);
            txn.open_table(MAIL_GLOBAL)?
                .insert(PLATFORM_KEY, serde_json::to_vec(&e)?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }
}
