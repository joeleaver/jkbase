//! `CloudflareDns`: the managed-mail [`DnsProvider`] (design §4(c), D7) — jkbase's own mail records
//! under `m.{domain}`, written through Cloudflare's API with a zone-scoped token that only this
//! process holds (never the sandboxed `jkbase-mail`).
//!
//! Cloudflare can't scope a token below a zone, so this token could repoint anything in the zone.
//! Every write is therefore fenced by [`MailDnsGuard`] HERE, independently of the reconciler's own
//! check: a create's name must be one of the owned record shapes, and an update or delete first
//! fetches the record by id and checks the name it has NOW (so no id — stale, guessed or confused —
//! can move or remove a record outside the fence), and an update's new name too (so a record can't
//! be moved in or out). Listing returns only records the guard accepts.

use anyhow::{Context, Result};
use jkbase_control::mail::dns::{DnsProvider, DnsRecord, ExistingRecord, MailDnsGuard};
use serde::Deserialize;
use std::time::Duration;

const CLOUDFLARE_API: &str = "https://api.cloudflare.com/client/v4";
/// Marks records as ours in Cloudflare's UI, for whoever looks at the zone by hand.
const RECORD_COMMENT: &str = "jkbase managed mail (control store is the source of truth; edits are reverted)";
const PAGE_SIZE: usize = 500;
/// Pages read per listing: bounds a pass against a runaway zone (500 × 40 = 20k records, far above
/// the 4 × MAX_MAIL_DOMAINS_TOTAL we can own).
const MAX_PAGES: u32 = 40;
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct CloudflareDns {
    client: reqwest::Client,
    api: String,
    zone_id: String,
    /// The API token. Never logged, never in a URL, never in an error.
    token: String,
    guard: MailDnsGuard,
}

#[derive(Deserialize)]
struct Envelope<T> {
    success: bool,
    #[serde(default)]
    errors: Vec<CfError>,
    result: Option<T>,
    #[serde(default)]
    result_info: Option<ResultInfo>,
}

#[derive(Deserialize)]
struct CfError {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct ResultInfo {
    #[serde(default)]
    total_pages: u32,
}

#[derive(Deserialize)]
struct CfRecord {
    id: String,
    name: String,
    #[serde(rename = "type")]
    rtype: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    priority: Option<u16>,
    #[serde(default)]
    ttl: u32,
}

#[derive(Deserialize)]
struct CfZone {
    name: String,
}

impl CloudflareDns {
    pub(crate) fn new(token: String, zone_id: String, guard: MailDnsGuard) -> Result<Self> {
        Self::with_api(CLOUDFLARE_API.to_string(), token, zone_id, guard)
    }

    pub(crate) fn with_api(api: String, token: String, zone_id: String, guard: MailDnsGuard) -> Result<Self> {
        anyhow::ensure!(!token.is_empty(), "empty Cloudflare token");
        anyhow::ensure!(
            !zone_id.is_empty() && zone_id.bytes().all(|b| b.is_ascii_alphanumeric()),
            "invalid Cloudflare zone id"
        );
        let client = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .connect_timeout(HTTP_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            api,
            zone_id,
            token,
            guard,
        })
    }

    fn records_url(&self) -> String {
        format!("{}/zones/{}/dns_records", self.api, self.zone_id)
    }

    /// Path segment for a record id: Cloudflare ids are hex; anything else is refused rather than
    /// spliced into a URL.
    fn record_url(&self, id: &str) -> Result<String> {
        anyhow::ensure!(
            !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric()),
            "invalid DNS record id"
        );
        Ok(format!("{}/{id}", self.records_url()))
    }

    async fn call<T: serde::de::DeserializeOwned>(&self, req: reqwest::RequestBuilder) -> Result<Envelope<T>> {
        let resp = req.bearer_auth(&self.token).send().await.context("Cloudflare request failed")?;
        let status = resp.status();
        let env: Envelope<T> = resp
            .json()
            .await
            .with_context(|| format!("Cloudflare response unreadable (HTTP {status})"))?;
        if !env.success {
            anyhow::bail!("Cloudflare API error (HTTP {status}): {:?}", env.errors);
        }
        Ok(env)
    }

    /// Check at boot that the token reaches the zone and that the zone actually contains the guard's
    /// suffix (label boundary), so a mistyped zone id can't aim the reconciler at another zone.
    pub(crate) async fn verify_zone(&self) -> Result<String> {
        let env: Envelope<CfZone> = self
            .call(self.client.get(format!("{}/zones/{}", self.api, self.zone_id)))
            .await?;
        let zone = env.result.context("Cloudflare zone lookup returned no zone")?.name.to_ascii_lowercase();
        let suffix = self.guard.suffix();
        anyhow::ensure!(
            suffix == zone || suffix.ends_with(&format!(".{zone}")),
            "mail DNS suffix '{suffix}' is not inside Cloudflare zone '{zone}'"
        );
        Ok(zone)
    }

    async fn get_record(&self, id: &str) -> Result<CfRecord> {
        let env: Envelope<CfRecord> = self.call(self.client.get(self.record_url(id)?)).await?;
        env.result.context("Cloudflare returned no record")
    }

    fn body(record: &DnsRecord) -> serde_json::Value {
        let mut b = serde_json::json!({
            "type": record.rtype.as_str(),
            "name": record.name,
            "content": record.content,
            "ttl": record.ttl,
            "comment": RECORD_COMMENT,
        });
        if let Some(p) = record.priority {
            b["priority"] = p.into();
        }
        b
    }
}

#[async_trait::async_trait]
impl DnsProvider for CloudflareDns {
    async fn preflight(&self) -> Result<()> {
        self.verify_zone().await.map(|_| ())
    }

    async fn list_records(&self) -> Result<Vec<ExistingRecord>> {
        let mut out = Vec::new();
        let filter = format!(".{}", self.guard.suffix());
        let mut page = 1u32;
        loop {
            let env: Envelope<Vec<CfRecord>> = self
                .call(self.client.get(self.records_url()).query(&[
                    ("per_page", PAGE_SIZE.to_string()),
                    ("page", page.to_string()),
                    ("name.endswith", filter.clone()),
                ]))
                .await?;
            for r in env.result.unwrap_or_default() {
                // The server-side filter is a convenience; the guard decides what is ours.
                if self.guard.classify(&r.name).is_some() {
                    out.push(ExistingRecord {
                        id: r.id,
                        name: r.name,
                        rtype: r.rtype,
                        content: r.content,
                        priority: r.priority,
                        ttl: r.ttl,
                    });
                }
            }
            let total = env.result_info.map(|i| i.total_pages).unwrap_or(1);
            if page >= total {
                break;
            }
            page += 1;
            anyhow::ensure!(page <= MAX_PAGES, "mail DNS listing exceeds {MAX_PAGES} pages");
        }
        Ok(out)
    }

    async fn create_record(&self, record: &DnsRecord) -> Result<()> {
        self.guard.check(&record.name)?;
        let _: Envelope<serde_json::Value> = self
            .call(self.client.post(self.records_url()).json(&Self::body(record)))
            .await?;
        Ok(())
    }

    async fn update_record(&self, id: &str, record: &DnsRecord) -> Result<()> {
        self.guard.check(&record.name)?;
        let current = self.get_record(id).await?;
        self.guard.check(&current.name)?;
        let _: Envelope<serde_json::Value> = self
            .call(self.client.put(self.record_url(id)?).json(&Self::body(record)))
            .await?;
        Ok(())
    }

    async fn delete_record(&self, id: &str) -> Result<()> {
        let current = self.get_record(id).await?;
        self.guard.check(&current.name)?;
        let _: Envelope<serde_json::Value> = self.call(self.client.delete(self.record_url(id)?)).await?;
        Ok(())
    }
}

impl std::fmt::Debug for CfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[cfg(test)]
#[path = "mail_dns_cloudflare_tests.rs"]
mod tests;
