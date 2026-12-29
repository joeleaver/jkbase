//! The `*.mail.{domain}` certificate of the managed mailboxes' client ports, and the TLS those
//! ports speak (docs/managed-mailboxes-design.md §4.1, §9). Only issued once the ports are on
//! ([`CertManager::enable_mail_cert`]).
//!
//! **Never ordered while `mail.{domain}` has no address record of its own.** The challenge is
//! published at `_acme-challenge.mail.{domain}`, and a name with something below it exists, so
//! from that moment `*.{domain}` stops answering for `mail.{domain}` (RFC 4592 §2.2.2) and the
//! mail edge's page there would be gone.

use super::CertManager;
use super::cert_files::needs_renewal;
use super::resolver::{Resolver, WildcardKind, classify_wildcard};
use crate::mail_ports::MAIL_ZONE_LABEL;
use anyhow::{Context, Result};
use jkbase_common::mail_names::{MailNames, is_platform_name};
use jkbase_common::routing::normalize_host;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;

/// The shared resolver, showing a mail client the certificate of a mail name or none: no name, or
/// any other name, a website's included, and the handshake fails.
#[derive(Debug)]
struct MailOnly {
    all: Arc<Resolver>,
    /// The customers' readable names.
    names: MailNames,
}

impl ResolvesServerCert for MailOnly {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.select(hello.server_name()?)
    }
}

impl MailOnly {
    fn select(&self, sni: &str) -> Option<Arc<CertifiedKey>> {
        let sni = normalize_host(sni);
        let platform = &self.all.platform_domain;
        if is_platform_name(&sni, platform) {
            return self.all.wildcard.read().unwrap().clone();
        }
        if self.names.has(&sni) {
            // Its own, never a wildcard over it.
            return self.all.hosts.read().unwrap().get(&sni).cloned();
        }
        match classify_wildcard(&sni, platform) {
            WildcardKind::Mail => self.all.mail_wildcard.read().unwrap().clone(),
            _ => None,
        }
    }
}

impl CertManager {
    /// Start keeping the `*.mail.` cert: load or issue it now in the background, and from then
    /// on renew it with the platform certs.
    pub fn enable_mail_cert(self: &Arc<Self>) {
        if self.mail_enabled.swap(true, Ordering::SeqCst) {
            return;
        }
        let mgr = self.clone();
        tokio::spawn(async move { mgr.ensure_mail_wildcard().await });
    }

    pub(super) fn mail_cert_due(&self) -> bool {
        let (cert, key) = self.zone_wildcard_paths(MAIL_ZONE_LABEL);
        self.mail_enabled.load(Ordering::SeqCst)
            && (!cert.exists() || !key.exists() || needs_renewal(&cert))
    }

    pub(super) async fn ensure_mail_wildcard(&self) {
        let slot = &self.resolver.mail_wildcard;
        self.ensure_zone_wildcard(MAIL_ZONE_LABEL, slot, self.mail_page_keeps_its_address())
            .await;
    }

    async fn mail_page_keeps_its_address(&self) -> Result<()> {
        let page = format!("{MAIL_ZONE_LABEL}.{}", self.cfg.domain);
        let has = self.cfg.dns_provider.has_address_record(&page).await;
        if !has.with_context(|| format!("asking whether {page} has an address record"))? {
            anyhow::bail!("{page} has no A or AAAA record of its own; create it first");
        }
        Ok(())
    }

    /// TLS for the mail ports. `alpn`: what a client that names a protocol must name (`imap`,
    /// `smtp`), so a browser tricked into connecting is refused; most mail programs name none.
    pub fn mail_server_config(&self, alpn: &[u8]) -> Arc<ServerConfig> {
        let mut cfg = ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(MailOnly {
                all: self.resolver.clone(),
                names: self.mail_names.clone(),
            }));
        cfg.alpn_protocols = vec![alpn.to_vec()];
        Arc::new(cfg)
    }
}

#[cfg(test)]
pub(super) mod tests;
