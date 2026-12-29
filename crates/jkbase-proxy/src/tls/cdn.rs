//! The certificate a CDN zone serves one project's files address with (docs/cdn-operations.md).
//!
//! **P0: its key leaves this server**, so it is good for that one name and no other. The wildcard's
//! key speaks for every project's files and never goes out; what is read back here is checked
//! again before it is handed on. The proxy itself never serves with these.
//!
//! Only projects that are switched on get one, and it is kept in `cdn/<host>/` when they are
//! switched off, for the next time. Let's Encrypt gives a domain 50 new names a week, the
//! platform's own certificates included: past [`NEW_PER_WEEK`] a new name waits. Renewals aren't
//! counted there. All of them take from the budget the tenants' orders share.

use super::cert_files::{certified_key_from_pem, covers, covers_names_below, needs_renewal};
use super::files::FILES_LABEL;
use super::{CertManager, unix_now};
use anyhow::{Context, Result};
use instant_acme::Identifier;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::info;

const NEW_PER_WEEK: usize = 25;
const WEEK: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const CERT: &str = "fullchain.pem";
const KEY: &str = "privkey.pem";

impl CertManager {
    /// `host`'s own certificate and key, PEM, also one that is due for renewal.
    pub fn cdn_cert_pem(&self, host: &str) -> Option<(String, String)> {
        let dir = self.cdn_cert_dir(host)?;
        let read = |name| std::fs::read_to_string(dir.join(name)).ok();
        let (cert, key) = (read(CERT)?, read(KEY)?);
        // Also that the two belong together: they are written one after the other.
        let ck = certified_key_from_pem(cert.as_bytes(), key.as_bytes()).ok()?;
        let alone = covers(&ck, host) && !covers_names_below(&ck, &self.files_zone());
        alone.then_some((cert, key))
    }

    /// Whether [`Self::order_cdn_cert`] would order one for `host` now.
    pub fn cdn_cert_due(&self, host: &str) -> bool {
        let Some(dir) = self.cdn_cert_dir(host) else {
            return false;
        };
        let missing = self.cdn_cert_pem(host).is_none();
        let key = format!("platform:{host}");
        (missing || needs_renewal(&dir.join(CERT)))
            && self.health.lock().unwrap().due(&key, unix_now())
    }

    /// Order `host`'s certificate. `None`: nothing to do yet, as it isn't due, is being ordered or
    /// backs off. The challenge is a name below `host`, so `host` must have a record of its own
    /// before this, or it resolves no more ([`super::files`]).
    pub async fn order_cdn_cert(&self, host: &str) -> Option<Result<()>> {
        if !self.cdn_cert_due(host) {
            return None;
        }
        let dir = self.cdn_cert_dir(host)?;
        // At a limit it backs off as after a failed order.
        let order = async {
            let renewal = dir.join(CERT).exists();
            anyhow::ensure!(
                renewal || self.cdn_certs_this_week() < NEW_PER_WEEK,
                "{NEW_PER_WEEK} names got a certificate for the CDN within a week; the next waits"
            );
            let budget = (self.tenant_bucket.lock().unwrap()).try_take(unix_now(), renewal);
            anyhow::ensure!(budget, "the certificate order budget is used up for now");
            info!(host, "ordering a certificate for the CDN via ACME DNS-01");
            tokio::fs::create_dir_all(&dir)
                .await
                .context("its directory")?;
            let identifiers = [Identifier::Dns(host.to_string())];
            let challenge = format!("_acme-challenge.{host}");
            self.provision_cert(&identifiers, &challenge, &dir.join(CERT), &dir.join(KEY))
                .await
        };
        let ordered = self.platform_order(host, order).await;
        self.flush_health().await;
        ordered
    }

    fn files_zone(&self) -> String {
        format!("{FILES_LABEL}.{}", self.cfg.domain)
    }

    /// Where `host`'s is. `None` unless it is one label below the files zone: it becomes a path.
    fn cdn_cert_dir(&self, host: &str) -> Option<PathBuf> {
        let project = host.strip_suffix(&self.files_zone())?.strip_suffix('.')?;
        crate::files::is_project_label(project).then(|| self.all_cdn_certs().join(host))
    }

    fn all_cdn_certs(&self) -> PathBuf {
        self.cfg.cert_dir.join("cdn")
    }

    /// How many names got their first one within a week: a directory's time is that of the files
    /// made in it, which a renewal only writes over.
    fn cdn_certs_this_week(&self) -> usize {
        let recent = |dir: &Path| {
            let made = std::fs::metadata(dir).and_then(|m| m.modified()).ok();
            // One from the future counts: the clock was set back.
            let age = made.map(|at| at.elapsed().unwrap_or_default());
            dir.join(CERT).exists() && age.is_none_or(|age| age < WEEK)
        };
        let dirs = std::fs::read_dir(self.all_cdn_certs());
        let dirs = dirs.into_iter().flatten().flatten();
        dirs.filter(|d| recent(&d.path())).count()
    }
}
