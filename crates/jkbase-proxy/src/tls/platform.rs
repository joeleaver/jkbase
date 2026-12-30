//! Platform certs: the apex `{domain}` + `*.{domain}` wildcard and the one-label-deeper ones,
//! `*.db.{domain}` here and `*.mail.{domain}` in `mail` (all DNS-01, platform-owned names, never metered), and the
//! reconcile loop that renews them and drives tenant issuance.

use super::cert_files::{covers_names_below, is_expired, needs_renewal, read_certified_key};
use super::{CertManager, unix_now};
use anyhow::{Context, Result};
use instant_acme::Identifier;
use jkbase_common::routing::is_wildcard_key;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_rustls::rustls::sign::CertifiedKey;
use tracing::{info, warn};

/// Custom-host orders run at most this many at a time per tick, so one tenant's slow
/// hosts can't serialize every other tenant's issuance and renewal behind them.
const CUSTOM_ORDER_CONCURRENCY: usize = 8;
/// How often the reconcile loop runs (wildcard renewal + custom issuance/retry).
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// DNS-01 orders sleep ~15s for propagation; the reconcile loop runs at most this many
/// tenant-wildcard orders per tick (concurrently), so a pile of them can't starve
/// custom-domain and platform renewals.
const MAX_WILDCARD_ORDERS_PER_TICK: usize = 4;
/// Longest the question whether a name may be ordered takes (DNS provider calls).
const ALLOWED_TIMEOUT: Duration = Duration::from_secs(60);

impl CertManager {
    /// Provision/renew the wildcard cert if missing or near expiry, and load it
    /// into the resolver. A cached cert serves at once, also one due for renewal: the order may
    /// take minutes, or fail. An error only if there is none for this domain.
    pub(super) async fn ensure_wildcard(&self) -> Result<()> {
        let (cert_path, key_path) = self.wildcard_paths();
        let cached = self.load_wildcard();
        if cached.is_ok() && !needs_renewal(&cert_path) {
            return Ok(());
        }
        if let Err(e) = &cached
            && cert_path.exists()
        {
            warn!(error = %e, "the cached wildcard certificate can't be used");
        }
        info!("provisioning wildcard certificate via ACME DNS-01");
        // Apex order: `{domain}` + `*.{domain}` both validate at the SAME challenge
        // name `_acme-challenge.{domain}`, so the order shares one challenge.
        let identifiers = [
            Identifier::Dns(self.cfg.domain.clone()),
            Identifier::Dns(format!("*.{}", self.cfg.domain)),
        ];
        let challenge = format!("_acme-challenge.{}", self.cfg.domain);
        if let Err(e) = self
            .provision_cert(&identifiers, &challenge, &cert_path, &key_path)
            .await
        {
            // Don't take the whole server down over a transient ACME/DNS error
            // if we already have a usable (if aging) cert; reconcile will retry.
            if cached.is_ok() {
                warn!(error = %e, "wildcard provisioning failed; using existing cert, will retry");
                return Ok(());
            }
            return Err(e).context("wildcard provisioning failed and no usable cert is cached");
        }
        self.load_wildcard()
    }

    /// Serve the cached wildcard cert, whatever its age, unless it is another domain's: the
    /// server's may have changed since it was issued.
    fn load_wildcard(&self) -> Result<()> {
        let (cert_path, key_path) = self.wildcard_paths();
        let ck = read_certified_key(&cert_path, &key_path)?;
        if !covers_names_below(&ck, &self.cfg.domain) {
            anyhow::bail!("{} is not for {}", cert_path.display(), self.cfg.domain);
        }
        *self.resolver.wildcard.write().unwrap() = Some(Arc::new(ck));
        Ok(())
    }

    /// Whether the start can go on with the cached wildcard cert, now loaded: one still valid,
    /// which the reconcile loop renews when due.
    pub(super) fn starts_with_cached_wildcard(&self) -> bool {
        !is_expired(&self.wildcard_paths().0) && self.load_wildcard().is_ok()
    }

    fn wildcard_paths(&self) -> (PathBuf, PathBuf) {
        let file = |name: &str| self.cfg.cert_dir.join(name);
        (file("fullchain.pem"), file("privkey.pem"))
    }

    /// Provision/renew the `*.db.{domain}` wildcard for the managed-DB reach plane and
    /// load it into the resolver's `db_wildcard` slot. Until it succeeds a `.db.{domain}`
    /// handshake fails closed.
    pub(super) async fn ensure_db_wildcard(&self) {
        self.ensure_zone_wildcard("db", &self.resolver.db_wildcard, async { Ok(()) })
            .await;
    }

    /// Provision/renew `*.{label}.{domain}` and load it into `slot`. BEST-EFFORT: unlike the
    /// apex wildcard a failure must NOT down the platform — the slot stays as it is and
    /// reconcile retries. `allowed` is asked before every order; its `Err` means none is made.
    /// A cached cert serves at once, also one due for renewal: the order may take minutes, or fail.
    pub(super) async fn ensure_zone_wildcard(
        &self,
        label: &str,
        slot: &RwLock<Option<Arc<CertifiedKey>>>,
        allowed: impl Future<Output = Result<()>>,
    ) {
        let (cert_path, key_path) = self.zone_wildcard_paths(label);
        let load = || match read_certified_key(&cert_path, &key_path) {
            Ok(ck) => *slot.write().unwrap() = Some(Arc::new(ck)),
            Err(e) => warn!(label, error = %e, "failed to load platform wildcard cert"),
        };
        let have_cached = cert_path.exists() && key_path.exists();
        if have_cached {
            load();
        }
        let fresh = have_cached && !needs_renewal(&cert_path);
        if !fresh {
            // Single-SAN order — its one authorization validates at
            // `_acme-challenge.{label}.{domain}` (NOT the apex name).
            let name = format!("*.{label}.{}", self.cfg.domain);
            let identifiers = [Identifier::Dns(name.clone())];
            let challenge = format!("_acme-challenge.{label}.{}", self.cfg.domain);
            let allowed = tokio::time::timeout(ALLOWED_TIMEOUT, allowed).await;
            let allowed = allowed.unwrap_or_else(|_| Err(anyhow::anyhow!("no answer from DNS")));
            let ordered = match allowed {
                Err(e) => Some(Err(e)),
                Ok(()) => {
                    // Under the platform-cert backoff (Let's Encrypt's failed-validation limit).
                    let order = async {
                        info!(
                            name,
                            "provisioning platform wildcard certificate via ACME DNS-01"
                        );
                        self.provision_cert(&identifiers, &challenge, &cert_path, &key_path)
                            .await
                    };
                    self.platform_order(&name, order).await
                }
            };
            match ordered {
                Some(Ok(())) => load(),
                Some(Err(e)) if have_cached => {
                    warn!(name, error = %e, "platform wildcard not renewed; using existing cert, will retry");
                }
                Some(Err(e)) => {
                    warn!(name, error = %e, "platform wildcard not issued; names under it are unreachable until it is, will retry");
                }
                // Backing off.
                None => {}
            }
        }
    }

    pub(super) fn zone_wildcard_paths(&self, label: &str) -> (PathBuf, PathBuf) {
        let file = |name: &str| self.cfg.cert_dir.join(format!("{label}-{name}.pem"));
        (file("fullchain"), file("privkey"))
    }

    /// Background loop: renew the wildcard near expiry and ensure/renew certs for
    /// every Active custom domain and tenant wildcard (covers proactive misses +
    /// DNS-pointed-late). A removed domain leaves the map, so it stops renewing.
    pub fn spawn_reconcile(self: &Arc<Self>) {
        let mgr = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(RECONCILE_INTERVAL).await;

                let cert_path = mgr.cfg.cert_dir.join("fullchain.pem");
                if needs_renewal(&cert_path) {
                    info!("wildcard certificate renewal triggered");
                    if let Err(e) = mgr.ensure_wildcard().await {
                        warn!(error = %e, "wildcard renewal failed");
                    }
                }

                // The `*.db` wildcard: renew near expiry OR retry if a prior provision
                // (e.g. at startup) never produced a cert (best-effort, so it can be absent).
                let db_cert_path = mgr.cfg.cert_dir.join("db-fullchain.pem");
                if !db_cert_path.exists() || needs_renewal(&db_cert_path) {
                    mgr.ensure_db_wildcard().await;
                }
                // The `*.mail` wildcard, once the mail ports are on.
                if mgr.mail_cert_due() {
                    mgr.ensure_mail_wildcard().await;
                }
                // The managed-mail MX cert, once a mail edge asked for it.
                if mgr.mx_cert_due() {
                    mgr.ensure_mx_cert().await;
                }

                // The files addresses' wildcards, once those are on. In their own tasks: an order
                // that fails or hangs holds up no other certificate.
                mgr.renew_file_certs();

                let (wildcards, mut custom_hosts): (Vec<String>, Vec<String>) = {
                    let map = mgr.domains.read().await;
                    map.keys()
                        .filter(|h| h.contains('.'))
                        .filter(|h| {
                            **h != mgr.cfg.domain && !h.ends_with(&format!(".{}", mgr.cfg.domain))
                        })
                        .cloned()
                        .partition(|h| is_wildcard_key(h))
                };
                for name in mgr.mail_names.held().keys() {
                    if !custom_hosts.contains(name) {
                        custom_hosts.push(name.clone());
                    }
                }
                // A bounded batch of DUE wildcard orders runs concurrently alongside the
                // custom-domain pass (itself bounded-concurrent); the rest wait for a later tick.
                let due: Vec<String> = {
                    let now = unix_now();
                    let book = mgr.health.lock().unwrap();
                    wildcards
                        .into_iter()
                        .filter(|h| book.due(h, now) && !mgr.host_cert_fresh(h))
                        .take(MAX_WILDCARD_ORDERS_PER_TICK)
                        .collect()
                };
                let mut orders = tokio::task::JoinSet::new();
                for host in due {
                    let m = mgr.clone();
                    orders.spawn(async move { m.ensure_cert(&host).await });
                }
                let mut custom = tokio::task::JoinSet::new();
                for host in custom_hosts {
                    if custom.len() >= CUSTOM_ORDER_CONCURRENCY {
                        custom.join_next().await;
                    }
                    let m = mgr.clone();
                    custom.spawn(async move { m.ensure_cert(&host).await });
                }
                while custom.join_next().await.is_some() {}
                while orders.join_next().await.is_some() {}
                mgr.flush_health().await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::tls::mail::tests::{Zone, cert, manager, silent_ca};
    use std::sync::Arc;

    /// The server's domain changed: what was issued for the old one doesn't serve the new one.
    #[tokio::test]
    async fn a_cached_wildcard_for_another_domain_is_not_served() {
        let dir = tempfile::tempdir().unwrap();
        let (ca, _) = silent_ca().await;
        let m = manager(dir.path(), Arc::new(Zone::default()), &ca).await;
        for (name, ours) in [
            ("*.example.test", true),
            ("*.other.test", false),
            ("*.test", false),
            ("*.old.example.test", false),
        ] {
            *m.resolver.wildcard.write().unwrap() = None;
            let (chain, key, _) = cert(name);
            std::fs::write(dir.path().join("fullchain.pem"), chain).unwrap();
            std::fs::write(dir.path().join("privkey.pem"), key).unwrap();
            assert_eq!(m.starts_with_cached_wildcard(), ours, "{name}");
            let served = m.resolver.wildcard.read().unwrap().is_some();
            assert_eq!(served, ours, "{name}");
        }
    }
}
