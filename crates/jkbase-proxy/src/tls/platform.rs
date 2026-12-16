//! Platform certs: the apex `{domain}` + `*.{domain}` wildcard and the `*.db.{domain}`
//! reach-plane wildcard (both DNS-01, platform-owned names, never metered), and the
//! reconcile loop that renews them and drives tenant issuance.

use super::cert_files::{needs_renewal, read_certified_key};
use super::{CertManager, unix_now};
use anyhow::{Context, Result};
use instant_acme::Identifier;
use jkbase_common::routing::is_wildcard_key;
use std::sync::Arc;
use std::time::Duration;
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

impl CertManager {
    /// Provision/renew the wildcard cert if missing or near expiry, and load it
    /// into the resolver.
    pub(super) async fn ensure_wildcard(&self) -> Result<()> {
        let cert_path = self.cfg.cert_dir.join("fullchain.pem");
        let key_path = self.cfg.cert_dir.join("privkey.pem");
        let have_cached = cert_path.exists() && key_path.exists();
        let fresh = have_cached && !needs_renewal(&cert_path);
        if !fresh {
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
                if have_cached {
                    warn!(error = %e, "wildcard provisioning failed; using existing cert, will retry");
                } else {
                    return Err(e)
                        .context("wildcard provisioning failed and no cached cert exists");
                }
            }
        }
        let ck = read_certified_key(&cert_path, &key_path)?;
        *self.resolver.wildcard.write().unwrap() = Some(Arc::new(ck));
        Ok(())
    }

    /// Provision/renew the `*.db.{domain}` wildcard for the managed-DB reach plane and
    /// load it into the resolver's `db_wildcard` slot. BEST-EFFORT: unlike the apex
    /// wildcard a failure must NOT down the platform — the slot stays `None` (a
    /// `.db.{domain}` handshake then fails closed) and reconcile retries.
    pub(super) async fn ensure_db_wildcard(&self) {
        let cert_path = self.cfg.cert_dir.join("db-fullchain.pem");
        let key_path = self.cfg.cert_dir.join("db-privkey.pem");
        let have_cached = cert_path.exists() && key_path.exists();
        let fresh = have_cached && !needs_renewal(&cert_path);
        if !fresh {
            // Single-SAN order — its one authorization validates at
            // `_acme-challenge.db.{domain}` (NOT the apex name).
            let name = format!("*.db.{}", self.cfg.domain);
            let identifiers = [Identifier::Dns(name.clone())];
            let challenge = format!("_acme-challenge.db.{}", self.cfg.domain);
            // Under the platform-cert backoff (Let's Encrypt's failed-validation limit).
            let order = async {
                info!("provisioning *.db wildcard certificate via ACME DNS-01");
                self.provision_cert(&identifiers, &challenge, &cert_path, &key_path)
                    .await
            };
            match self.platform_order(&name, order).await {
                Some(Ok(())) => {}
                Some(Err(e)) if have_cached => {
                    warn!(error = %e, "db wildcard provisioning failed; using existing cert, will retry (backing off)");
                }
                Some(Err(e)) => {
                    warn!(error = %e, "db wildcard provisioning failed; managed-DB ingress unavailable until it succeeds (backing off)");
                    return;
                }
                // Backing off: serve the cached cert if there is one.
                None if have_cached => {}
                None => return,
            }
        }
        match read_certified_key(&cert_path, &key_path) {
            Ok(ck) => *self.resolver.db_wildcard.write().unwrap() = Some(Arc::new(ck)),
            Err(e) => warn!(error = %e, "failed to load db wildcard cert"),
        }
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
                // The managed-mail MX cert, once a mail edge asked for it.
                if mgr.mx_cert_due() {
                    mgr.ensure_mx_cert().await;
                }

                let (wildcards, custom_hosts): (Vec<String>, Vec<String>) = {
                    let map = mgr.domains.read().await;
                    map.keys()
                        .filter(|h| h.contains('.'))
                        .filter(|h| {
                            **h != mgr.cfg.domain && !h.ends_with(&format!(".{}", mgr.cfg.domain))
                        })
                        .cloned()
                        .partition(|h| is_wildcard_key(h))
                };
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
