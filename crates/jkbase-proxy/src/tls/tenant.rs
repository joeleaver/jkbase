//! Tenant-host issuance: verified custom domains (HTTP-01) and tenant wildcards (DNS-01
//! via CNAME delegation) — gating, the on-disk cache, release, and the orders themselves.

use super::cert_files::{ASSUMED_CERT_LIFETIME, cert_cache_dir, needs_renewal, read_certified_key};
use super::health::ISSUE_BACKOFF_BASE;
use super::precheck::{
    ACME_CA_IDENTITY, PRECHECK_DEADLINE, Precheck, caa_permits, delegation_in_place,
};
use super::{CertManager, OrderPermit, TlsConfig, unix_now};
use anyhow::{Context, Result};
use instant_acme::Identifier;
use jkbase_common::mail_names::Points;
use jkbase_common::routing::{WILDCARD_PREFIX, is_wildcard_key, normalize_host};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{info, warn};

impl CertManager {
    /// The shared pre-order gates for a TENANT cert, in cost order — all before any ACME
    /// call: the host's own backoff slot, then the free DNS pre-checks (`precheck`: the
    /// delegation CNAME for a wildcard; CAA for both), then the global tenant bucket,
    /// then the owner's persisted budget. `false` = don't order now (state recorded).
    /// A tenant-caused precheck failure is a give-up strike iff `may_give_up`; a failed
    /// lookup never is.
    async fn gate_tenant_order(
        &self,
        host: &str,
        precheck: impl Future<Output = std::result::Result<(), Precheck>>,
        may_give_up: bool,
    ) -> bool {
        if !self.with_health(|h| h.begin(host, unix_now())) {
            return false;
        }
        let precheck = async {
            tokio::time::timeout(PRECHECK_DEADLINE, precheck)
                .await
                .unwrap_or_else(|_| {
                    Err(Precheck::Transient(anyhow::anyhow!(
                        "pre-order DNS checks exceeded {PRECHECK_DEADLINE:?}"
                    )))
                })
        };
        match precheck.await {
            Ok(()) => {}
            Err(Precheck::Tenant(e)) => {
                self.record_failure(host, &e, may_give_up);
                return false;
            }
            Err(Precheck::Transient(e)) => {
                self.record_failure(host, &e, false);
                return false;
            }
        }
        // A renewal (a cert is already loaded) may dip into the renewal reserve.
        let renewal = self.has_cert(host);
        if !self
            .tenant_bucket
            .lock()
            .unwrap()
            .try_take(unix_now(), renewal)
        {
            // Platform-wide throttle: not the tenant's failure; retried next tick.
            self.with_health(|h| h.release(host));
            info!(host = %host, "tenant ACME order budget (global) exhausted; deferring");
            return false;
        }
        match self.cfg.order_gate.as_ref().map(|g| g(host)) {
            None | Some(OrderPermit::Allowed) => true,
            Some(OrderPermit::Denied { retry_at }) => {
                self.tenant_bucket.lock().unwrap().refund();
                let until = retry_at.unwrap_or_else(|| unix_now() + ISSUE_BACKOFF_BASE);
                self.with_health(|h| h.block(host, until));
                warn!(host = %host, retry_at = until, "owner's ACME order budget exhausted");
                false
            }
        }
    }

    fn record_failure(&self, host: &str, e: &anyhow::Error, strike: bool) {
        if self.with_health(|h| h.fail(host, unix_now(), strike)) {
            warn!(host = %host, error = format!("{e:#}"),
                "certificate issuance failed repeatedly; giving up until re-verified");
        } else {
            warn!(host = %host, error = format!("{e:#}"), "certificate issuance failed (backing off)");
        }
    }

    pub(super) fn load_cached_hosts(&self) {
        self.load_cached_dir("custom", "");
        self.load_cached_dir("wildcard", WILDCARD_PREFIX);
    }

    /// Load every `<dir>/<name>/{fullchain,privkey}.pem` into the resolver under
    /// `<key_prefix><name>` (wildcards live on disk by base, keyed `*.<base>`).
    fn load_cached_dir(&self, dir: &str, key_prefix: &str) {
        let dir = self.cfg.cert_dir.join(dir);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let host = format!("{key_prefix}{}", entry.file_name().to_string_lossy());
            let cert = entry.path().join("fullchain.pem");
            let key = entry.path().join("privkey.pem");
            match read_certified_key(&cert, &key) {
                Ok(ck) => {
                    self.resolver
                        .hosts
                        .write()
                        .unwrap()
                        .insert(host.clone(), Arc::new(ck));
                    info!(host = %host, "loaded cached custom-domain certificate");
                }
                Err(e) => warn!(host = %host, error = %e, "failed to load cached cert"),
            }
        }
    }

    /// Whether we're allowed to issue for `host`: it must be an Active custom
    /// domain (present in the domain map and not a platform subdomain), or a mail server
    /// name whose DNS leads here now, renewals included: else the order can only fail.
    async fn is_issuable(&self, host: &str) -> bool {
        if host == self.cfg.domain || host.ends_with(&format!(".{}", self.cfg.domain)) {
            return false; // covered by the wildcard
        }
        if !host.contains('.') {
            return false; // bare label = platform subdomain
        }
        if host.contains('*') {
            return false; // wildcards are DNS-01 only — see ensure_wildcard_cert
        }
        self.domains.read().await.contains_key(host) || self.mail_names.points(host) == Points::Here
    }

    /// Unload cached per-host / wildcard certs whose host is not an Active domain (a row
    /// purged at boot, or one whose removal failed to delete the cache). Call once the
    /// domain map is built: until then a released `*.<base>` cert would keep answering
    /// SNI for every label under it, and a re-claim would read it as already Issued.
    /// Files stay on disk (a re-claim overwrites them); only serving stops.
    pub async fn unload_unmapped_certs(&self) {
        let map = self.domains.read().await;
        let names = self.mail_names.held();
        self.resolver.hosts.write().unwrap().retain(|host, _| {
            let keep = map.contains_key(host) || names.contains_key(host);
            if !keep {
                info!(host = %host, "not an active domain; cached certificate not served");
            }
            keep
        });
    }

    fn host_cert_dir(&self, host: &str) -> Option<PathBuf> {
        cert_cache_dir(&self.cfg.cert_dir, host)
    }

    /// Stop serving + renewing a released host's cert and delete its cache. Called when
    /// a custom/wildcard domain is removed (or its project deleted).
    pub fn forget_cert(&self, host: &str) {
        let host = normalize_host(host);
        self.resolver.hosts.write().unwrap().remove(&host);
        self.with_health(|h| h.reset(&host));
        if let Some(dir) = self.host_cert_dir(&host)
            && dir.exists()
        {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => info!(host = %host, "removed certificate for released domain"),
                Err(e) => warn!(host = %host, error = %e, "failed to remove released certificate"),
            }
        }
    }

    /// A cert for `host` is loaded and still inside its (assumed) lifetime.
    pub fn host_cert_live(&self, host: &str) -> bool {
        self.has_cert(host)
            && self
                .host_cert_dir(host)
                .and_then(|d| std::fs::metadata(d.join("fullchain.pem")).ok())
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age < ASSUMED_CERT_LIFETIME)
    }

    pub(super) fn host_cert_fresh(&self, host: &str) -> bool {
        if !self.resolver.hosts.read().unwrap().contains_key(host) {
            return false;
        }
        let Some(dir) = self.host_cert_dir(host) else {
            return false;
        };
        let cert = dir.join("fullchain.pem");
        cert.exists() && !needs_renewal(&cert)
    }

    /// Ensure a valid cert exists for a verified custom `host` (HTTP-01) or tenant
    /// wildcard `*.<base>` (DNS-01 via delegation), issuing if needed. Best-effort,
    /// deduped, backed off on failure, and metered (see [`Self::gate_tenant_order`]).
    pub async fn ensure_cert(&self, host: &str) {
        if is_wildcard_key(host) {
            return self.ensure_wildcard_cert(host).await;
        }
        if !self.is_issuable(host).await || self.host_cert_fresh(host) {
            return;
        }
        let caa = async {
            if caa_permits(&self.cfg.dns_lookup, host, false).await? {
                Ok(())
            } else {
                Err(Precheck::Tenant(anyhow::anyhow!(
                    "CAA forbids {ACME_CA_IDENTITY} for {host}"
                )))
            }
        };
        if !self.gate_tenant_order(host, caa, false).await {
            return;
        }

        info!(host = %host, "issuing custom-domain certificate via ACME HTTP-01");
        match self.issue_http01(host).await {
            Ok(ck) => {
                // Hold the domain map across the insert: a removal takes the map's WRITE
                // lock before `forget_cert`, so it either happened already (we see it and
                // drop what finalize_order wrote) or runs after our insert (and forgets it).
                // The mail names are held the same way, for the same reason.
                let map = self.domains.read().await;
                let ours = {
                    let names = self.mail_names.held();
                    let ours = map.contains_key(host) || names.contains_key(host);
                    if ours {
                        let mut hosts = self.resolver.hosts.write().unwrap();
                        hosts.insert(host.to_string(), Arc::new(ck));
                    }
                    ours
                };
                if ours {
                    drop(map);
                    self.with_health(|h| h.succeed(host));
                    info!(host = %host, "custom-domain certificate issued");
                } else {
                    drop(map);
                    self.forget_cert(host);
                    // forget_cert keeps the in-flight marker for a concurrent order —
                    // which is THIS one; free the slot or the host could never issue
                    // again (e.g. re-added to another project) until a restart.
                    self.with_health(|h| h.succeed(host));
                }
            }
            Err(e) => self.record_failure(host, &e, false),
        }
    }

    /// Issue/renew a tenant wildcard's cert. Gated EXACTLY like a custom host: `host`
    /// must be an Active domain-map entry — and it must carry the delegation label
    /// control minted, which is the only place its DNS-01 TXT is ever published.
    /// Backed off exponentially and abandoned after [`WILDCARD_MAX_FAILURES`] until the
    /// owner re-verifies ([`Self::request_cert`]).
    ///
    /// [`WILDCARD_MAX_FAILURES`]: super::health::WILDCARD_MAX_FAILURES
    async fn ensure_wildcard_cert(&self, host: &str) {
        let label = match self.domains.read().await.get(host) {
            Some(t) => t.acme_delegation.clone(),
            None => return, // not (or no longer) an Active wildcard
        };
        let Some(order) = wildcard_order(host, label.as_deref(), &self.cfg) else {
            warn!(host = %host, "wildcard has no usable ACME delegation; not issuing");
            return;
        };
        if self.host_cert_fresh(host) {
            return;
        }
        let base = host.strip_prefix(WILDCARD_PREFIX).unwrap_or(host);
        // No order (and no spend on the shared ACME account) unless the CA can actually
        // reach our TXT through the tenant's CNAME and CAA lets it issue — re-checked
        // before EVERY order, renewals included; the tenant can change DNS any time.
        let prechecks = async {
            if !delegation_in_place(&self.cfg.dns_lookup, base, &order.challenge_name).await? {
                return Err(Precheck::Tenant(anyhow::anyhow!(
                    "_acme-challenge.{base} no longer CNAMEs to {}",
                    order.challenge_name
                )));
            }
            if !caa_permits(&self.cfg.dns_lookup, base, true).await? {
                return Err(Precheck::Tenant(anyhow::anyhow!(
                    "CAA forbids {ACME_CA_IDENTITY} for *.{base}"
                )));
            }
            Ok(())
        };
        // A cert that is still VALIDLY serving never gives up for good: its renewals only
        // back off (capped, budget-metered), so a platform-side outage (DNS provider, CA,
        // DoH) can't strand every tenant wildcard until each owner re-verifies. Once it has
        // expired, failures are strikes again — otherwise an abandoned or deliberately
        // unvalidatable wildcard would order (from the renewal reserve) forever.
        let first_issue = !self.host_cert_live(host);
        if !self.gate_tenant_order(host, prechecks, first_issue).await {
            return;
        }
        match self
            .run_wildcard_order(host, label.as_deref(), &order)
            .await
        {
            Ok(()) => self.with_health(|h| h.succeed(host)),
            Err(e) => self.record_failure(host, &e, first_issue),
        }
    }

    async fn run_wildcard_order(
        &self,
        host: &str,
        label: Option<&str>,
        order: &WildcardOrder,
    ) -> Result<()> {
        let dir = self
            .host_cert_dir(host)
            .ok_or_else(|| anyhow::anyhow!("unsafe cert cache name"))?;
        tokio::fs::create_dir_all(&dir)
            .await
            .context("cannot create wildcard cert dir")?;
        let (cert_path, key_path) = (dir.join("fullchain.pem"), dir.join("privkey.pem"));
        info!(host = %host, challenge = %order.challenge_name,
            "issuing wildcard certificate via ACME DNS-01 (CNAME delegation)");
        self.provision_cert(
            &order.identifiers,
            &order.challenge_name,
            &cert_path,
            &key_path,
        )
        .await?;
        let ck = read_certified_key(&cert_path, &key_path)?;
        // Removed (or re-registered under a new label) while the order ran: don't
        // resurrect a released name's cert. The map is held across the insert (see
        // `ensure_cert`).
        let map = self.domains.read().await;
        let still_ours = map
            .get(host)
            .is_some_and(|t| t.acme_delegation.as_deref() == label);
        if still_ours {
            self.resolver
                .hosts
                .write()
                .unwrap()
                .insert(host.to_string(), Arc::new(ck));
            info!(host = %host, "wildcard certificate issued");
        } else {
            drop(map);
            self.forget_cert(host);
        }
        Ok(())
    }
}

/// A tenant wildcard's ACME DNS-01 order: the single `*.<base>` identifier, validated at
/// `_acme-challenge.<base>`, which the tenant CNAMEs to `<label>.<delegation zone>` —
/// so THAT is where we publish (the CA follows the CNAME). `None` without a sane label
/// (1–63 lowercase alnum; minted by control) — never publish under anything else.
struct WildcardOrder {
    identifiers: Vec<Identifier>,
    challenge_name: String,
}

fn wildcard_order(host: &str, label: Option<&str>, cfg: &TlsConfig) -> Option<WildcardOrder> {
    let base = host.strip_prefix(WILDCARD_PREFIX)?;
    let label = label?;
    let label_ok = !label.is_empty()
        && label.len() <= 63
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if base.is_empty() || !label_ok {
        return None;
    }
    Some(WildcardOrder {
        identifiers: vec![Identifier::Dns(host.to_string())],
        challenge_name: format!("{label}.{}", cfg.acme_delegation_zone),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::default_acme_delegation_zone;
    use crate::tls::dns_provider::DnsProvider;
    use crate::tls::rfc2136::Rfc2136Provider;
    use async_trait::async_trait;

    fn cfg_with_zone(zone: &str) -> TlsConfig {
        struct NoDns;
        #[async_trait]
        impl DnsProvider for NoDns {
            async fn create_txt(&self, _: &str, _: &str) -> Result<String> {
                unreachable!()
            }
            async fn delete_txt(&self, _: &str) -> Result<()> {
                unreachable!()
            }
        }
        TlsConfig {
            domain: "jkbase.app".into(),
            cert_dir: PathBuf::from("/nonexistent"),
            dns_provider: Arc::new(NoDns),
            acme_email: "ops@example.com".into(),
            acme_directory: None,
            acme_ca_root: None,
            acme_delegation_zone: zone.into(),
            dns_lookup: Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })),
            order_gate: None,
            tenant_orders_per_3h: 60,
            tenant_renewal_reserve_percent: 33,
        }
    }

    #[test]
    fn wildcard_order_publishes_only_at_the_minted_delegation_name() {
        let cfg = cfg_with_zone(&default_acme_delegation_zone("jkbase.app"));
        let label = "0123456789abcdef0123456789abcdef";
        let o = wildcard_order("*.play.develup.win", Some(label), &cfg).unwrap();
        // One wildcard identifier (the base apex is not part of a wildcard route) …
        assert_eq!(o.identifiers.len(), 1);
        assert!(matches!(&o.identifiers[0], Identifier::Dns(d) if d == "*.play.develup.win"));
        // … validated at `_acme-challenge.play.develup.win`, which the tenant CNAMEs here.
        assert_eq!(
            o.challenge_name,
            format!("{label}._acme-delegation.jkbase.app")
        );
        // No/garbled label → no order at all (never publish under a tenant-shaped name).
        for bad in [
            None,
            Some(""),
            Some("../x"),
            Some("ABC"),
            Some("a.b"),
            Some("_x"),
        ] {
            assert!(
                wildcard_order("*.play.develup.win", bad, &cfg).is_none(),
                "{bad:?}"
            );
        }
        assert!(wildcard_order("play.develup.win", Some(label), &cfg).is_none());
    }

    #[test]
    fn rfc2136_backend_can_write_the_delegated_challenge_name() {
        // RFC2136_ZONE defaults to --domain; the delegation zone sits under it, so the
        // existing backend writes wildcard challenges with no extra config.
        let p = Rfc2136Provider::new(
            "192.0.2.1:53",
            "jkbase.app",
            "acme-key",
            "c2VjcmV0",
            "hmac-sha256",
        )
        .unwrap();
        let cfg = cfg_with_zone(&default_acme_delegation_zone("jkbase.app"));
        let o = wildcard_order("*.play.develup.win", Some("ab12"), &cfg).unwrap();
        assert!(p.record_and_zone(&o.challenge_name, "v").is_ok());
        // …and it can NEVER be pointed at the tenant's own zone.
        assert!(
            p.record_and_zone("_acme-challenge.play.develup.win", "v")
                .is_err()
        );
    }
}
