//! `jkbase-s3` — the client for the remote S3 providers that hold jkbase's encrypted copies
//! (OVH Object Storage today; any S3 with versioning + Object Lock later). It speaks exactly
//! what backups, the keeper and the slow tier need: uploads that return their **version id**,
//! reads and deletes **by version id**, ranged reads, listing every version, and reading and
//! extending **Object Lock retention**. Design: `docs/cold-storage-tier-design.md`.
//!
//! Every object is addressed by `(key, version_id)` once written, never by key alone: a
//! second upload under a used name must not change what a record names.
//!
//! What it trusts from the provider is only what the design lists (names, version ids, sizes,
//! upload times, lock dates). Contents are sealed by `jkbase-seal` before they get here and
//! checked after they come back; this crate moves bytes and never interprets them.

use bytes::Bytes;
use reqwest::{Method, StatusCode};
use std::time::Duration;

mod error;
mod multipart;
mod objects;
mod retention;
pub mod time;
mod versions;
mod xml;

pub use error::{Error, Result};
pub use objects::{ObjectHead, PutResult};
pub use retention::Retention;
pub use versions::{VersionEntry, VersionKind};

/// Connection settings. Credentials are the caller's to load (the server's add-and-read key,
/// the keeper's own key, or the outside check's list-only key); this crate never reads files.
#[derive(Clone)]
pub struct S3Config {
    /// `https://host[:port]` (no path). Plain `http` only when `allow_http`.
    pub endpoint: String,
    /// Signing region, e.g. `us-east-va` for OVH Virginia.
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
    /// Permit `http://` (local test servers only).
    pub allow_http: bool,
    /// jkbase's own tenant object-store host (`storage.<domain>`). An endpoint on it is
    /// refused: storing our copies inside the thing they back up would be circular.
    pub forbid_host: Option<String>,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key", &self.access_key)
            .field("secret_key", &"<redacted>")
            .finish()
    }
}

/// S3's storage classes we use. Infrequent Access holds the nightly copies; Standard holds
/// the hourly ones (no 30-day minimum).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageClass {
    Standard,
    InfrequentAccess,
}

impl StorageClass {
    pub fn as_header(self) -> &'static str {
        match self {
            Self::Standard => "STANDARD",
            Self::InfrequentAccess => "STANDARD_IA",
        }
    }
}

/// Request bodies: in memory, or a byte range of a local file streamed from disk.
pub(crate) enum Body {
    Empty,
    Bytes(Bytes),
    File {
        path: std::path::PathBuf,
        offset: u64,
        len: u64,
    },
}

/// One prepared request: what is signed is exactly what is sent.
pub(crate) struct Req<'a> {
    pub method: Method,
    /// Object key, or `None` for a bucket-level request.
    pub key: Option<&'a str>,
    pub query: Vec<(String, String)>,
    /// Extra headers, lower-case names; all are signed.
    pub headers: Vec<(&'static str, String)>,
    /// Hex SHA-256 of the body (it is signed, so the provider rejects any other body).
    pub payload_sha256: String,
    pub body: Body,
}

/// SHA-256 of the empty body.
pub(crate) const EMPTY_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// How many times an idempotent request is retried after a 5xx, a 429 or a network error.
const RETRIES: u32 = 4;

pub struct S3Client {
    cfg: S3Config,
    host: String,
    http: reqwest::Client,
    /// Files larger than this go up in parts ([`S3Client::with_multipart`]).
    multipart_above: u64,
    part_size: u64,
}

/// S3's own bounds on a part (the last part may be smaller) and on a single PUT.
const MIN_PART: u64 = 5 << 20;
const MAX_PART: u64 = 5 << 30;

impl S3Client {
    pub fn new(cfg: S3Config) -> Result<Self> {
        let (scheme, rest) = cfg
            .endpoint
            .split_once("://")
            .ok_or_else(|| Error::Config(format!("endpoint {} has no scheme", cfg.endpoint)))?;
        match scheme {
            "https" => {}
            "http" if cfg.allow_http => {}
            _ => {
                return Err(Error::Config(format!(
                    "endpoint scheme {scheme} not allowed"
                )));
            }
        }
        let host = rest.trim_end_matches('/').to_ascii_lowercase();
        if host.is_empty() || host.contains('/') || host.contains('@') {
            return Err(Error::Config(format!(
                "endpoint {} must be scheme://host[:port]",
                cfg.endpoint
            )));
        }
        if let Some(own) = &cfg.forbid_host {
            let own = own.trim().trim_end_matches('.').to_ascii_lowercase();
            let bare = host.split(':').next().unwrap_or_default();
            if !own.is_empty() && (bare == own || bare.ends_with(&format!(".{own}"))) {
                return Err(Error::Config(format!(
                    "endpoint {host} is jkbase's own object store"
                )));
            }
        }
        if cfg.bucket.is_empty() || cfg.bucket.contains('/') {
            return Err(Error::Config("bad bucket name".into()));
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            // No overall timeout: a multi-GiB upload is legitimately long. Stalls are caught
            // by the read timeout.
            .read_timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| Error::Config(format!("http client: {e}")))?;
        Ok(Self {
            cfg,
            host,
            http,
            multipart_above: objects::SINGLE_PUT_MAX,
            part_size: multipart::PART,
        })
    }

    /// Upload files larger than `above` bytes in parts of `part` bytes, instead of the
    /// defaults (1 GiB, 256 MiB). Both must be within S3's 5 MiB..=5 GiB, `part <= above`.
    pub fn with_multipart(mut self, above: u64, part: u64) -> Result<Self> {
        if !(MIN_PART..=MAX_PART).contains(&part) || !(part..=MAX_PART).contains(&above) {
            return Err(Error::Config(format!(
                "multipart above {above} in {part}-byte parts is outside S3's limits"
            )));
        }
        self.multipart_above = above;
        self.part_size = part;
        Ok(self)
    }

    pub fn bucket(&self) -> &str {
        &self.cfg.bucket
    }

    fn path(&self, key: Option<&str>) -> String {
        match key {
            Some(k) => format!("/{}/{k}", self.cfg.bucket),
            None => format!("/{}/", self.cfg.bucket),
        }
    }

    /// Send `req`, retrying transient failures (every request here is idempotent: PUTs of a
    /// fixed body under a fixed key create at worst an extra version nothing names). A
    /// non-2xx answer becomes [`Error::Api`].
    pub(crate) async fn send(&self, req: Req<'_>) -> Result<reqwest::Response> {
        let mut attempt = 0;
        loop {
            match self.send_once(&req).await {
                Err(e) if e.is_retryable() && attempt < RETRIES => {
                    attempt += 1;
                    let wait = Duration::from_millis(250 * 4u64.pow(attempt - 1));
                    tracing::debug!(error = %e, attempt, "s3 request failed; retrying");
                    tokio::time::sleep(wait).await;
                }
                other => return other,
            }
        }
    }

    async fn send_once(&self, req: &Req<'_>) -> Result<reqwest::Response> {
        let path = self.path(req.key);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let extra: Vec<(&str, &str)> = req.headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let (auth, amzd) = jkbase_sigv4::sign_header_with(
            req.method.as_str(),
            &self.host,
            &path,
            &req.query,
            &req.payload_sha256,
            &extra,
            &self.cfg.access_key,
            &self.cfg.secret_key,
            &self.cfg.region,
            now,
        );
        let mut url = format!(
            "{}{}",
            self.cfg.endpoint.trim_end_matches('/'),
            jkbase_sigv4::uri_encode(&path, false)
        );
        let q = jkbase_sigv4::canonical_query(&req.query, "");
        if !q.is_empty() {
            url.push('?');
            url.push_str(&q);
        }
        let mut rb = self
            .http
            .request(req.method.clone(), url)
            .header("authorization", auth)
            .header("x-amz-date", amzd)
            .header("x-amz-content-sha256", &req.payload_sha256);
        for (k, v) in &req.headers {
            rb = rb.header(*k, v.trim());
        }
        rb = match &req.body {
            Body::Empty => rb.header("content-length", "0"),
            Body::Bytes(b) => rb.body(b.clone()),
            Body::File { path, offset, len } => {
                use tokio::io::{AsyncReadExt, AsyncSeekExt};
                let mut f = tokio::fs::File::open(path).await?;
                f.seek(std::io::SeekFrom::Start(*offset)).await?;
                let stream = tokio_util::io::ReaderStream::with_capacity(f.take(*len), 256 * 1024);
                rb.header("content-length", len.to_string())
                    .body(reqwest::Body::wrap_stream(stream))
            }
        };
        let resp = rb.send().await.map_err(Error::Http)?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Err(Error::api(status, &text))
    }
}

pub(crate) fn is_not_found(e: &Error) -> bool {
    matches!(e, Error::Api { status, .. } if *status == StatusCode::NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(endpoint: &str) -> S3Config {
        S3Config {
            endpoint: endpoint.into(),
            region: "us-east-va".into(),
            bucket: "b".into(),
            access_key: "AK".into(),
            secret_key: "SECRET".into(),
            allow_http: false,
            forbid_host: Some("storage.jkbase.app".into()),
        }
    }

    #[test]
    fn refuses_own_store_plain_http_and_paths() {
        assert!(S3Client::new(cfg("https://s3.us-east-va.io.cloud.ovh.us")).is_ok());
        for bad in [
            "https://storage.jkbase.app",
            "https://STORAGE.jkbase.app:443",
            "https://x.storage.jkbase.app",
            "http://s3.example.com",
            "s3.example.com",
            "https://s3.example.com/bucket",
            "https://user@s3.example.com",
        ] {
            assert!(S3Client::new(cfg(bad)).is_err(), "{bad} must be refused");
        }
        assert!(!format!("{:?}", cfg("https://x")).contains("SECRET"));
    }
}
