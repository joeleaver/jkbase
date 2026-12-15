//! Fetching SNS signing certificates. The trust in a cert comes from *where* it was fetched: only
//! from the pinned `sns.<region>.amazonaws.com` host (checked by the caller), over HTTPS verified
//! against the webpki roots, with no redirects (a redirect would leave the pinned host).

use std::time::Duration;

use anyhow::{Context, bail};

/// Signing certs are ~2 KiB; anything past this isn't one.
pub const MAX_CERT_BYTES: usize = 64 * 1024;

/// Fetches PEM bytes for an already-validated cert URL. A trait so tests can hand in their own
/// self-signed cert without a network.
#[async_trait::async_trait]
pub trait CertFetcher: Send + Sync {
    async fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>>;
}

pub struct HttpsCertFetcher {
    client: reqwest::Client,
}

impl HttpsCertFetcher {
    pub fn new() -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .context("building the SNS cert client")?;
        Ok(Self { client })
    }
}

#[async_trait::async_trait]
impl CertFetcher for HttpsCertFetcher {
    async fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        let mut resp = self
            .client
            .get(url)
            .send()
            .await
            .context("fetching SNS cert")?;
        if !resp.status().is_success() {
            bail!("SNS cert fetch: HTTP {}", resp.status());
        }
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_CERT_BYTES as u64)
        {
            bail!("SNS cert too large");
        }
        // Content-Length can lie or be absent: count what actually arrives.
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.context("reading SNS cert")? {
            if body.len() + chunk.len() > MAX_CERT_BYTES {
                bail!("SNS cert too large");
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}
