//! TLS for the proxy.
//!
//! A single [`CertManager`] backs a dynamic rustls cert resolver:
//! - the `*.jkbase.app` + apex **wildcard** is provisioned via ACME DNS-01
//!   (Cloudflare) and held in memory so it can be renewed in place;
//! - **per-custom-domain** certs are issued on demand via ACME HTTP-01 (the
//!   proxy already owns port 80) and cached on disk under `certs/custom/<host>/`;
//! - **tenant wildcard** (`*.<base>`) certs are issued via ACME DNS-01 through CNAME
//!   delegation: the tenant points `_acme-challenge.<base>` at
//!   `<random-label>.<acme_delegation_zone>` and we publish the TXT there with the SAME
//!   platform DNS-01 backend. Cached under `certs/wildcard/<base>/`.
//!
//! Issuance for a custom host or wildcard only happens when it is an Active entry in
//! the shared domain map (i.e. ownership was verified) — never for arbitrary SNI — and
//! a wildcard's TXT goes ONLY to the label control minted for it (carried on its
//! `DomainTarget`), never to a tenant-chosen name.
//!
//! Layout: `resolver` picks a cert by SNI; `platform` issues the platform wildcards
//! and runs the reconcile loop, `mail` and `mx` add the mail names, `files` the files addresses, `cdn` single ones of those for
//! the CDN; `tenant` issues custom-domain / tenant-wildcard certs,
//! gated by `precheck` (DNS) and `health` (backoff, budgets); `acme` holds the
//! account and order flows, `cert_files` the on-disk cache; `dns_provider` and
//! `rfc2136` are the DNS-01 backends.

mod acme;
mod cdn;
mod cert_files;
mod dns_provider;
mod files;
mod health;
mod mail;
mod mx;
mod platform;
mod precheck;
mod resolver;
mod rfc2136;
mod tenant;

pub use dns_provider::{CloudflareProvider, DnsProvider};
pub(crate) use files::FILES_LABEL;
pub use precheck::DnsLookup;
pub use rfc2136::Rfc2136Provider;

use crate::DomainMap;
use acme::obtain_account;
use anyhow::Result;
use health::{ISSUE_HEALTH_FILE, IssueHealthBook, TokenBucket, load_health};
use instant_acme::Account;
use jkbase_common::mail_names::MailNames;
use resolver::Resolver;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::RwLock as AsyncRwLock;
use tokio_rustls::rustls::ServerConfig;

/// Verdict of the per-tenant order budget on one prospective order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderPermit {
    /// Charged to the owning tenant; go.
    Allowed,
    /// Over budget (next slot frees at `retry_at`, unix secs) or not a registered host.
    Denied { retry_at: Option<u64> },
}

/// Charge one tenant cert order to its owner's persisted budget (server-built over the
/// control store, so spent orders survive removal, re-add and restart). `host` is the
/// domain-map key.
pub type OrderGate = Arc<dyn Fn(&str) -> OrderPermit + Send + Sync>;

#[derive(Clone)]
pub struct TlsConfig {
    pub domain: String,
    pub cert_dir: PathBuf,
    /// The ACME DNS-01 backend used to provision the wildcard cert (Cloudflare,
    /// RFC2136, …). Behind `Arc<dyn>` so the config stays cheap to clone and the
    /// vendor choice is made once at startup.
    pub dns_provider: Arc<dyn DnsProvider>,
    pub acme_email: String,
    /// ACME directory URL overriding Let's Encrypt (production / `staging`): a private CA
    /// (step-ca, …) or a test CA (Pebble). `None` = Let's Encrypt.
    pub acme_directory: Option<String>,
    /// PEM root(s) to trust for the ACME API's own TLS, when the CA isn't publicly trusted.
    pub acme_ca_root: Option<PathBuf>,
    /// Zone (under `domain`, writable by `dns_provider`) holding the TXT answers for
    /// tenant wildcards' delegated `_acme-challenge` CNAMEs.
    pub acme_delegation_zone: String,
    /// DNS reads for the pre-order checks (delegation CNAME, CAA).
    pub dns_lookup: DnsLookup,
    /// Per-tenant persisted order budget; `None` = unmetered (tests / embedders).
    pub order_gate: Option<OrderGate>,
    /// Global cap on tenant-initiated orders per 3 h (see [`TokenBucket`]).
    pub tenant_orders_per_3h: u32,
    /// Percent of that bucket only renewals of already-issued certs may use.
    pub tenant_renewal_reserve_percent: u32,
}

/// A host's cert state, for the control API's `tls` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostCertState {
    Missing,
    Issued,
    /// Issuance stopped, no cert serving: gave up (`retry_at: None`, re-verify to retry)
    /// or the owner's order budget is spent (`retry_at: Some(unix)`).
    Failed {
        retry_at: Option<u64>,
    },
    /// Like `Failed`, but the previous cert still serves until it expires.
    RenewalFailed {
        retry_at: Option<u64>,
    },
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Default ACME delegation zone for a platform domain. The leading underscore keeps it
/// out of the tenant namespace: no project/subdomain label can contain `_`.
pub fn default_acme_delegation_zone(platform_domain: &str) -> String {
    format!("_acme-delegation.{platform_domain}")
}

pub struct CertManager {
    cfg: TlsConfig,
    domains: DomainMap,
    account: Account,
    resolver: Arc<Resolver>,
    /// ACME HTTP-01 challenge responses: token → key authorization.
    challenges: Arc<AsyncRwLock<HashMap<String, String>>>,
    /// Tenant-cert issuance health (dedupe, backoff, give-up, budget blocks); persisted.
    health: Mutex<IssueHealthBook>,
    /// `health` changed since the last [`Self::flush_health`].
    health_dirty: std::sync::atomic::AtomicBool,
    /// Serializes [`Self::flush_health`]: a reconcile tick and an explicit request can
    /// flush concurrently, and they share one temp file.
    health_flush: AsyncMutex<()>,
    /// Global budget for tenant-initiated orders.
    tenant_bucket: Mutex<TokenBucket>,
    /// Keep the `mx.{domain}` cert (a mail edge is configured): [`Self::enable_mx_cert`].
    mx_enabled: std::sync::atomic::AtomicBool,
    /// Keep the `*.mail.{domain}` cert (the mail ports are on): [`Self::enable_mail_cert`].
    mail_enabled: std::sync::atomic::AtomicBool,
    /// Customers' mail server names: each gets a certificate like a custom domain's, but only while
    /// DNS leads here.
    mail_names: MailNames,
    /// Keep the `*.files.{domain}` cert: [`Self::enable_files_cert`].
    files_enabled: std::sync::atomic::AtomicBool,
    /// Keep the `*.signed.{domain}` cert: [`Self::enable_signed_cert`].
    signed_enabled: std::sync::atomic::AtomicBool,
}

impl CertManager {
    /// Build the manager: load-or-create the ACME account, ensure the wildcard
    /// cert, and load any cached per-host certs. Blocks on wildcard provisioning
    /// (as the old startup path did) so HTTPS is ready before serving.
    pub async fn new(cfg: TlsConfig, domains: DomainMap, staging: bool) -> Result<Arc<Self>> {
        tokio::fs::create_dir_all(&cfg.cert_dir).await?;
        let account = obtain_account(&cfg, staging).await?;

        let health = load_health(&cfg.cert_dir.join(ISSUE_HEALTH_FILE));
        let tenant_bucket = TokenBucket::per_3h(
            cfg.tenant_orders_per_3h,
            cfg.tenant_renewal_reserve_percent,
            unix_now(),
        );
        let resolver = Arc::new(Resolver {
            platform_domain: cfg.domain.clone(),
            wildcard: RwLock::new(None),
            db_wildcard: RwLock::new(None),
            mail_wildcard: RwLock::new(None),
            files_wildcard: RwLock::new(None),
            signed_wildcard: RwLock::new(None),
            hosts: RwLock::new(HashMap::new()),
        });

        let mgr = Arc::new(CertManager {
            cfg,
            domains,
            account,
            resolver,
            challenges: Arc::new(AsyncRwLock::new(HashMap::new())),
            health: Mutex::new(health),
            health_dirty: std::sync::atomic::AtomicBool::new(false),
            health_flush: AsyncMutex::new(()),
            tenant_bucket: Mutex::new(tenant_bucket),
            mx_enabled: std::sync::atomic::AtomicBool::new(false),
            mail_enabled: std::sync::atomic::AtomicBool::new(false),
            mail_names: MailNames::default(),
            files_enabled: std::sync::atomic::AtomicBool::new(false),
            signed_enabled: std::sync::atomic::AtomicBool::new(false),
        });

        // An order may take minutes, so the start waits for one only if nothing valid is cached.
        if !mgr.starts_with_cached_wildcard() {
            mgr.ensure_wildcard().await?;
        }
        // Best-effort: the platform (web hosting) must boot even if the DB-ingress cert
        // can't issue; reconcile retries. Failure leaves the db_wildcard slot None.
        mgr.ensure_db_wildcard().await;
        mgr.load_cached_hosts();
        Ok(mgr)
    }

    pub fn server_config(&self) -> Arc<ServerConfig> {
        let mut cfg = ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(self.resolver.clone());
        // Advertise the managed-DB reach-plane ALPN alongside `http/1.1` (the edge
        // speaks http1). The DB ingress demuxes on a negotiated `jkbase-db`; `http/1.1`
        // MUST be listed too — otherwise a normal client that offers ALPN with no
        // overlap would get a fatal `no_application_protocol` alert. Clients that send
        // no ALPN at all negotiate nothing and take the HTTP path exactly as before.
        cfg.alpn_protocols = vec![crate::db_preamble::DB_ALPN.to_vec(), b"http/1.1".to_vec()];
        Arc::new(cfg)
    }

    /// HTTP-01 challenge body for `token`, if one is currently outstanding.
    pub async fn challenge_response(&self, token: &str) -> Option<String> {
        self.challenges.read().await.get(token).cloned()
    }

    /// The list of mail server names this manager goes by, for whoever keeps it.
    pub fn mail_names(&self) -> MailNames {
        self.mail_names.clone()
    }

    /// Whether a per-host certificate has been issued and loaded for `host`.
    pub fn has_cert(&self, host: &str) -> bool {
        self.resolver.hosts.read().unwrap().contains_key(host)
    }

    /// `host`'s cert state (issued / pending / stopped) for the control API.
    pub fn cert_state(&self, host: &str) -> HostCertState {
        let stopped = self.health.lock().unwrap().stopped(host, unix_now());
        match (self.has_cert(host), stopped) {
            (true, None) => HostCertState::Issued,
            (true, Some(retry_at)) => HostCertState::RenewalFailed { retry_at },
            (false, Some(retry_at)) => HostCertState::Failed { retry_at },
            (false, None) => HostCertState::Missing,
        }
    }

    /// An explicit issuance request (a domain was just verified / re-verified): clear
    /// `host`'s backoff and give-up, then try now. Still bound by both order budgets
    /// (control only re-arms within the tenant's). The reconcile loop calls
    /// [`Self::ensure_cert`] instead, which honours the backoff.
    pub fn request_cert(self: &Arc<Self>, host: String) {
        self.with_health(|h| h.reset(&host));
        let mgr = self.clone();
        tokio::spawn(async move {
            mgr.ensure_cert(&host).await;
            mgr.flush_health().await;
        });
    }
}
