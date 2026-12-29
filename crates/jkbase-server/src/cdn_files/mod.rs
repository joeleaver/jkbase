//! The files address as the CDN needs it: a project's hostname, the certificate its zone serves,
//! and the one DNS record that sends visitors to the zone or back (docs/cdn-operations.md).
//!
//! `*.files.<domain>` leads every project's name here, so a project off the CDN has no record. One
//! on it has a CNAME to its zone. A third state, a CNAME to [`Names::direct`] that only the
//! wildcard answers for, leads here too, while the wildcard doesn't answer for the name itself:
//! whatever exists *below* a name makes the name exist (RFC 4592), and a certificate's challenge is
//! below it.
//!
//! **P0: only `<project>.files.<domain>` is ever written** ([`Names::project`]), checked here and
//! again by whoever talks to the DNS provider, and only where the record is one made here. Another's is
//! reported and left alone.

mod cloudflare;
pub(crate) mod origin;
#[cfg(test)]
mod tests;

pub(crate) use cloudflare::Cloudflare;

use anyhow::{Result, ensure};
use async_trait::async_trait;
use jkbase_cdn::{Certificate, Secret};
use jkbase_control::cdn::FilesAddress;
use jkbase_control::store::Store;
use jkbase_objectstore::ObjectChangedHook;
use jkbase_proxy::tls::{CertManager, DnsLookup};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use tracing::{info, warn};

/// Which names are files addresses.
#[derive(Clone)]
pub(crate) struct Names {
    /// `files.<domain>`.
    zone: String,
}

impl Names {
    pub(crate) fn new(domain: &str) -> Self {
        Self {
            zone: format!("files.{}", domain.to_ascii_lowercase()),
        }
    }

    /// The project whose files address `host` is. No wildcard, nothing deeper, and nothing with an
    /// underscore is one.
    fn project<'a>(&self, host: &'a str) -> Option<&'a str> {
        let label = host.strip_suffix(&self.zone)?.strip_suffix('.')?;
        crate::objectstore_service::is_valid_project_id(label).then_some(label)
    }

    /// A name nobody can have, so `*.files.<domain>` answers for it.
    fn direct(&self) -> String {
        format!("_direct.{}", self.zone)
    }

    fn check(&self, host: &str) -> Result<()> {
        ensure!(
            self.project(host).is_some(),
            "{host:?} is no project's files address"
        );
        Ok(())
    }
}

/// A DNS record at a name.
#[derive(Debug, Clone)]
pub(crate) struct Record {
    id: String,
    rtype: String,
    content: String,
    /// Made here.
    ours: bool,
}

impl Record {
    /// Decides where the name leads.
    fn leads(&self) -> bool {
        matches!(self.rtype.as_str(), "A" | "AAAA" | "CNAME")
    }

    fn is_to(&self, target: &str) -> bool {
        self.rtype == "CNAME" && plain(&self.content) == target
    }
}

/// The records of the DNS zone the files addresses are in. Writes are for files addresses alone, and
/// change or remove only a record made here: the implementation checks both.
#[async_trait]
pub(crate) trait Records: Send + Sync {
    /// Every record of exactly `name`.
    async fn at(&self, name: &str) -> Result<Vec<Record>>;
    /// A CNAME, with a TTL of [`TTL`].
    async fn create(&self, host: &str, target: &str) -> Result<()>;
    async fn change(&self, id: &str, host: &str, target: &str) -> Result<()>;
    async fn remove(&self, id: &str, host: &str) -> Result<()>;
}

/// Of the records made here. [`jkbase_control::cdn::DNS_WAIT_SECS`] counts on 300 at most.
const TTL: u32 = 120;

/// Certificates for single files addresses ([`CertManager`]'s, but for tests).
#[async_trait]
pub(crate) trait Certificates: Send + Sync {
    /// Chain and key, PEM.
    fn have(&self, host: &str) -> Option<(String, String)>;
    fn due(&self, host: &str) -> bool;
    /// `None`: not now.
    async fn order(&self, host: &str) -> Option<Result<()>>;
}

#[async_trait]
impl Certificates for CertManager {
    fn have(&self, host: &str) -> Option<(String, String)> {
        self.cdn_cert_pem(host)
    }

    fn due(&self, host: &str) -> bool {
        self.cdn_cert_due(host)
    }

    async fn order(&self, host: &str) -> Option<Result<()>> {
        self.order_cdn_cert(host).await
    }
}

/// [`FilesAddress`], for the CDN.
pub(crate) struct CdnFiles(Arc<Inner>);

struct Inner {
    names: Names,
    records: Arc<dyn Records>,
    certs: Arc<dyn Certificates>,
    /// What public DNS says.
    lookup: DnsLookup,
    /// One change at a time: each is several calls.
    changing: tokio::sync::Mutex<()>,
    /// Hosts whose certificate is being ordered.
    ordering: Mutex<HashSet<String>>,
}

impl CdnFiles {
    pub(crate) fn new(
        names: Names,
        records: Arc<dyn Records>,
        certs: Arc<dyn Certificates>,
        lookup: DnsLookup,
    ) -> Self {
        Self(Arc::new(Inner {
            names,
            records,
            certs,
            lookup,
            changing: Default::default(),
            ordering: Default::default(),
        }))
    }
}

#[async_trait]
impl FilesAddress for CdnFiles {
    async fn hostname(&self, project_id: &str) -> Result<String, String> {
        let host = format!("{project_id}.{}", self.0.names.zone);
        self.0.names.check(&host).map_err(text)?;
        Ok(host)
    }

    async fn certificate(&self, project_id: &str) -> Result<Certificate, String> {
        let host = self.hostname(project_id).await?;
        // The old one serves until the new one is there.
        let have = self.0.certs.have(&host);
        if self.0.certs.due(&host) {
            self.0.clone().order_in_background(host.clone());
        }
        let (chain_pem, key) = have.ok_or_else(|| {
            format!(
                "the certificate for {host} is being ordered: a few minutes, \
                 longer if many were ordered lately"
            )
        })?;
        Ok(Certificate {
            chain_pem,
            key_pem: Secret::new(key),
        })
    }

    async fn point_at_zone(&self, host: &str, cname: &str) -> Result<(), String> {
        self.0.point_at_zone(host, cname).await.map_err(text)
    }

    async fn point_away(&self, host: &str) -> Result<bool, String> {
        self.0.point_away(host).await.map_err(text)
    }
}

impl Inner {
    async fn point_at_zone(&self, host: &str, cname: &str) -> Result<()> {
        self.names.check(host)?;
        let target = plain(cname);
        let label =
            |l: &str| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        ensure!(
            target.contains('.') && target.split('.').all(label),
            "the zone's own name {cname:?} is no hostname"
        );
        let _one = self.changing.lock().await;
        self.set(host, &target).await?;
        let now = self.ours(host).await?;
        ensure!(
            now.is_some_and(|r| r.is_to(&target)),
            "the DNS provider didn't keep the record of {host}"
        );
        Ok(())
    }

    async fn point_away(&self, host: &str) -> Result<bool> {
        self.names.check(host)?;
        {
            let _one = self.changing.lock().await;
            if let Some(r) = self.ours(host).await? {
                self.clear(host, &r).await?;
            }
        }
        // What the wildcard says is no way to a zone, even if it is a CNAME itself.
        let direct = self.names.direct();
        let mut here = self.asked(&direct).await?;
        here.insert(direct);
        Ok(self.asked(host).await?.is_subset(&here))
    }

    /// The names public DNS has `name` lead to.
    async fn asked(&self, name: &str) -> Result<HashSet<String>> {
        let answers = (self.lookup)(name.to_string(), "CNAME").await?;
        Ok(answers.iter().map(|a| plain(a)).collect())
    }

    /// The record made here that decides where `host` leads. An error if another's does.
    async fn ours(&self, host: &str) -> Result<Option<Record>> {
        let mut all = self.records.at(host).await?;
        all.retain(Record::leads);
        if let Some(r) = all.iter().find(|r| !r.ours) {
            anyhow::bail!(
                "{host} has a DNS record this server didn't make ({} {}), which it won't touch: remove it",
                r.rtype,
                r.content
            );
        }
        ensure!(all.len() <= 1, "{host} has more than one DNS record");
        Ok(all.pop())
    }

    async fn set(&self, host: &str, target: &str) -> Result<()> {
        match self.ours(host).await? {
            Some(r) if r.is_to(target) => Ok(()),
            Some(r) => self.records.change(&r.id, host, target).await,
            None => self.records.create(host, target).await,
        }
    }

    /// Lead `host` here again, whose record is `r`: without one, unless something below the name
    /// keeps the wildcard from answering for it.
    async fn clear(&self, host: &str, r: &Record) -> Result<()> {
        let ordering = lock(&self.ordering).contains(host);
        let below = format!("_acme-challenge.{host}");
        if !ordering && self.records.at(&below).await?.is_empty() {
            return self.records.remove(&r.id, host).await;
        }
        let direct = self.names.direct();
        if r.is_to(&direct) {
            return Ok(());
        }
        self.records.change(&r.id, host, &direct).await
    }

    fn order_in_background(self: Arc<Self>, host: String) {
        if !lock(&self.ordering).insert(host.clone()) {
            return;
        }
        let it = Ordering { of: self, host };
        tokio::spawn(async move {
            if let Err(e) = it.of.order(&it.host).await {
                warn!(host = it.host, "cdn: no certificate: {e:#}");
            }
            let (of, host) = (it.of.clone(), it.host.clone());
            drop(it);
            if let Err(e) = of.tidy(&host).await {
                warn!(
                    host,
                    "cdn: the DNS record for the order is still there: {e:#}"
                );
            }
        });
    }

    async fn order(&self, host: &str) -> Result<()> {
        {
            let _one = self.changing.lock().await;
            if self.ours(host).await?.is_none() {
                self.records.create(host, &self.names.direct()).await?;
            }
        }
        if let Some(done) = self.certs.order(host).await {
            done?;
            info!(host, "cdn: certificate ordered");
        }
        Ok(())
    }

    /// Take away what [`Self::order`] put there, unless it leads to a zone by now.
    async fn tidy(&self, host: &str) -> Result<()> {
        let _one = self.changing.lock().await;
        match self.ours(host).await? {
            Some(r) if r.is_to(&self.names.direct()) => self.clear(host, &r).await,
            _ => Ok(()),
        }
    }
}

/// `host` counts as being ordered for as long as this is there, also if the order panics.
struct Ordering {
    of: Arc<Inner>,
    host: String,
}

impl Drop for Ordering {
    fn drop(&mut self) {
        lock(&self.of.ordering).remove(&self.host);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A name as compared.
fn plain(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn text(e: anyhow::Error) -> String {
    format!("{e:#}")
}

/// Tells the CDN of every object of `project_id` that is written or deleted. The write fails if
/// that can't be put on record, or the old file would stay in the cache unnoticed.
pub(crate) fn changed_hook(control: Store, project_id: String) -> ObjectChangedHook {
    Arc::new(move |bucket, key| {
        let told = control.cdn_file_changed(&project_id, bucket, key);
        told.map_err(|e| std::io::Error::other(format!("{e:#}")))
    })
}
