//! The certificates of the files addresses, `*.files.{domain}` (public files) and
//! `*.signed.{domain}` (files behind signed links): docs/static-edge-cdn-design.md, Part B. Each
//! is only ordered once its address is on, by its own switch.
//!
//! **Never ordered before the zone holds the address record.** The challenge is published at
//! `_acme-challenge.files.{domain}`, and a name with something below it exists, so from that moment
//! `*.{domain}` answers for nothing below `files.{domain}` (RFC 4592 §2.2.2): `*.files.{domain}`
//! must have a record of its own first. Nor does it answer for `files.{domain}` itself any more.
//! That name is reserved, so only a project that had it before misses it, and there a record is
//! needed too: without one there is a warning, and the order is made.

use super::CertManager;
use super::cert_files::needs_renewal;
use anyhow::{Context, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::warn;

pub(crate) const FILES_LABEL: &str = "files";
pub(crate) const SIGNED_LABEL: &str = "signed";

impl CertManager {
    /// Start keeping the `*.files.` cert: load or issue it now in the background, and from then on
    /// renew it with the platform certs.
    pub fn enable_files_cert(self: &Arc<Self>) {
        self.enable_file_cert(FILES_LABEL);
    }

    /// [`Self::enable_files_cert`] for `*.signed.`.
    pub fn enable_signed_cert(self: &Arc<Self>) {
        self.enable_file_cert(SIGNED_LABEL);
    }

    fn enable_file_cert(self: &Arc<Self>, label: &'static str) {
        if !self.file_cert_switch(label).swap(true, Ordering::SeqCst) {
            let mgr = self.clone();
            tokio::spawn(async move { mgr.ensure_file_wildcard(label).await });
        }
    }

    fn file_cert_switch(&self, label: &str) -> &AtomicBool {
        match label {
            FILES_LABEL => &self.files_enabled,
            _ => &self.signed_enabled,
        }
    }

    /// Order, in the background, whichever of the two is on and due. An order still in flight, or
    /// one backing off, is not made again ([`Self::platform_order`]).
    pub(super) fn renew_file_certs(self: &Arc<Self>) {
        for label in [FILES_LABEL, SIGNED_LABEL] {
            if self.file_cert_due(label) {
                let mgr = self.clone();
                tokio::spawn(async move { mgr.ensure_file_wildcard(label).await });
            }
        }
    }

    pub(super) fn file_cert_due(&self, label: &str) -> bool {
        let (cert, key) = self.zone_wildcard_paths(label);
        self.file_cert_switch(label).load(Ordering::SeqCst)
            && (!cert.exists() || !key.exists() || needs_renewal(&cert))
    }

    pub(super) async fn ensure_file_wildcard(&self, label: &str) {
        let slot = match label {
            FILES_LABEL => &self.resolver.files_wildcard,
            _ => &self.resolver.signed_wildcard,
        };
        self.ensure_zone_wildcard(label, slot, self.has_its_addresses(label))
            .await;
    }

    async fn has_its_addresses(&self, label: &str) -> Result<()> {
        let zone = format!("{label}.{}", self.cfg.domain);
        let name = format!("*.{zone}");
        let has = self.cfg.dns_provider.has_address_record(&name).await;
        if !has.with_context(|| format!("asking whether {name} has an address record"))? {
            anyhow::bail!("{name} has no A or AAAA record of its own; create it first");
        }
        if !matches!(
            self.cfg.dns_provider.has_address_record(&zone).await,
            Ok(true)
        ) {
            warn!(
                name = zone,
                "no address record of its own was found for this name; with the certificate's \
                 challenge it stops resolving, which only matters if a project has it"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
