//! The `mx.{domain}` certificate for the managed-mail MX's STARTTLS (M4,
//! docs/managed-mail-design.md §4(a)). Its own single-name cert, so the mail edge (which parses
//! untrusted SMTP) never holds the platform wildcard's key: a compromised edge could then
//! impersonate `mx.` and nothing else. DNS-01 like the other platform certs; best-effort (a
//! failure leaves STARTTLS unoffered, never the platform down); renewed by
//! [`CertManager::spawn_reconcile`]. Only issued once the server runs a mail edge
//! ([`CertManager::enable_mx_cert`]).

use super::CertManager;
use super::cert_files::needs_renewal;
use instant_acme::Identifier;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tracing::{info, warn};

const MX_CERT: &str = "mx-fullchain.pem";
const MX_KEY: &str = "mx-privkey.pem";

impl CertManager {
    fn mx_paths(&self) -> (PathBuf, PathBuf) {
        (
            self.cfg.cert_dir.join(MX_CERT),
            self.cfg.cert_dir.join(MX_KEY),
        )
    }

    /// The MX's host name.
    pub fn mx_host(&self) -> String {
        format!("mx.{}", self.cfg.domain)
    }

    /// Start keeping the `mx.` cert: issue it now in the background if missing or due, and from
    /// then on renew it with the platform certs.
    pub fn enable_mx_cert(self: &Arc<Self>) {
        if self.mx_enabled.swap(true, Ordering::SeqCst) {
            return;
        }
        let mgr = self.clone();
        tokio::spawn(async move { mgr.ensure_mx_cert().await });
    }

    pub(super) fn mx_cert_due(&self) -> bool {
        let (cert, key) = self.mx_paths();
        self.mx_enabled.load(Ordering::SeqCst)
            && (!cert.exists() || !key.exists() || needs_renewal(&cert))
    }

    pub(super) async fn ensure_mx_cert(&self) {
        let (cert, key) = self.mx_paths();
        if cert.exists() && key.exists() && !needs_renewal(&cert) {
            return;
        }
        let host = self.mx_host();
        let identifiers = [Identifier::Dns(host.clone())];
        let challenge = format!("_acme-challenge.{host}");
        // Under the platform-cert backoff: a failing name retried every tick would pass Let's
        // Encrypt's failed-validation limit and lock the MX cert out.
        let order = async {
            info!(host = %host, "provisioning mx certificate via ACME DNS-01");
            self.provision_cert(&identifiers, &challenge, &cert, &key)
                .await
        };
        if let Some(Err(e)) = self.platform_order(&host, order).await {
            warn!(error = %e, "mx certificate provisioning failed; inbound STARTTLS unavailable until it succeeds (backing off)");
        }
    }

    /// The `mx.` cert chain and key, PEM, for the mail edge (over its local socket only).
    pub fn mx_cert_pem(&self) -> Option<(String, String)> {
        let (cert, key) = self.mx_paths();
        let c = std::fs::read_to_string(cert).ok()?;
        let k = std::fs::read_to_string(key).ok()?;
        Some((c, k))
    }
}
