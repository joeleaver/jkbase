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
use futures_util::StreamExt;
use jkbase_pace::ReadLimit;
use reqwest::{Method, StatusCode};
use std::time::Duration;

mod body;
mod error;
mod multipart;
mod objects;
mod retention;
mod stall;
pub mod time;
mod versions;
mod xml;

pub use error::{Error, Result};
pub use objects::{ObjectHead, PutResult};
pub use retention::{BucketLock, Retention};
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
pub(crate) const RETRIES: u32 = 4;
/// The wait before the first retry; each later one is four times as long.
const FIRST_WAIT: Duration = Duration::from_millis(250);

pub struct S3Client {
    cfg: S3Config,
    /// `scheme://host[:port]` as parsed, and the `host[:port]` that is signed: both come from
    /// one parse, so the signed `Host` is exactly the one reqwest sends (a default port is
    /// dropped from both).
    base: String,
    host: String,
    http: reqwest::Client,
    /// For sending files: without the read timeout, which also runs while a body is sent and
    /// would end any upload that takes longer than it. [`stall`] watches these instead.
    http_files: reqwest::Client,
    stall: Duration,
    first_wait: Duration,
    /// What reading the files it sends, and writing those it fetches, waits for.
    limit: ReadLimit,
    /// Files larger than this go up in parts ([`S3Client::with_multipart`]).
    multipart_above: u64,
    part_size: u64,
}

/// S3's own bounds on a part (the last part may be smaller) and on a single PUT.
const MIN_PART: u64 = 5 << 20;
const MAX_PART: u64 = 5 << 30;

impl S3Client {
    pub fn new(cfg: S3Config) -> Result<Self> {
        Self::stalling_after(cfg, stall::STALL)
    }

    fn stalling_after(cfg: S3Config, stall: Duration) -> Result<Self> {
        let shape = || {
            Error::Config(format!(
                "endpoint {} must be scheme://host[:port]",
                cfg.endpoint
            ))
        };
        let url = reqwest::Url::parse(&cfg.endpoint).map_err(|_| shape())?;
        match url.scheme() {
            "https" => {}
            "http" if cfg.allow_http => {}
            other => {
                return Err(Error::Config(format!(
                    "endpoint scheme {other} not allowed"
                )));
            }
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(shape());
        }
        let name = url.host_str().filter(|h| !h.is_empty()).ok_or_else(shape)?;
        let host = match url.port() {
            Some(p) => format!("{name}:{p}"),
            None => name.to_string(),
        };
        let base = format!("{}://{host}", url.scheme());
        // Catches a misconfiguration, not an attacker: an IP literal or a CNAME to our own
        // store gets past it.
        if let Some(own) = &cfg.forbid_host {
            let own = own.trim().trim_end_matches('.').to_ascii_lowercase();
            let bare = name.trim_end_matches('.').to_ascii_lowercase();
            if !own.is_empty() && (bare == own || bare.ends_with(&format!(".{own}"))) {
                return Err(Error::Config(format!(
                    "endpoint {host} is jkbase's own object store"
                )));
            }
        }
        if cfg.bucket.is_empty() || cfg.bucket.contains('/') {
            return Err(Error::Config("bad bucket name".into()));
        }
        let builder = || {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(20))
                // A redirect is an answer like any other that isn't 2xx: an error. Followed, some
                // other page's 200 to a DELETE or a lock would be read as done.
                .redirect(reqwest::redirect::Policy::none())
        };
        let built = |b: reqwest::ClientBuilder| {
            b.build()
                .map_err(|e| Error::Config(format!("http client: {e}")))
        };
        // No overall timeout: a multi-GiB transfer is legitimately long. Stalls are caught.
        let http = built(builder().read_timeout(stall))?;
        let http_files = built(builder())?;
        Ok(Self {
            cfg,
            base,
            host,
            http,
            http_files,
            stall,
            first_wait: FIRST_WAIT,
            limit: ReadLimit::none(),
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

    /// Read the files it sends no faster than `limit`, each time they are read: once for their
    /// digests, then as they go out, and again on every retry. What [`get_to_file`] writes counts
    /// as well.
    ///
    /// [`get_to_file`]: Self::get_to_file
    pub fn with_read_limit(mut self, limit: ReadLimit) -> Self {
        self.limit = limit;
        self
    }

    /// Retry as often as ever, with shorter waits.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_first_wait(mut self, wait: Duration) -> Self {
        self.first_wait = wait;
        self
    }

    /// About how long it waits before its first retry, for callers with retries of their own.
    pub fn first_wait(&self) -> Duration {
        self.first_wait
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

    /// Send `req`, retrying transient failures. A non-2xx answer becomes [`Error::Api`].
    ///
    /// Retries are safe for what this crate sends, with two known costs, both bounded by the
    /// keeper's rule that versions no record names are deleted once their lock ends:
    /// - a retried PUT, or a retried multipart create, can leave an extra version or an
    ///   unfinished upload nothing names (the bucket needs an abort-incomplete-uploads rule);
    /// - a retried CompleteMultipartUpload whose first 200 was lost gets `NoSuchUpload`, so the
    ///   caller sees a failure for an upload that did land, and sends it again.
    pub(crate) async fn send(&self, req: Req<'_>) -> Result<reqwest::Response> {
        let mut attempt = 0;
        loop {
            match self.send_once(&req).await {
                Err(e) if e.is_retryable() && attempt < RETRIES => {
                    attempt += 1;
                    let wait = backoff(self.first_wait, attempt);
                    tracing::debug!(error = %e, attempt, "s3 request failed; retrying");
                    tokio::time::sleep(wait).await;
                }
                other => return other,
            }
        }
    }

    /// The canonical path and the full URL of `req`: the path is what is signed, and the URL
    /// is built from the same encoding so that what is sent parses back to it.
    fn target(&self, req: &Req<'_>) -> Result<(String, String)> {
        if let Some(k) = req.key {
            check_key(k)?;
        }
        let path = self.path(req.key);
        let mut url = format!("{}{}", self.base, jkbase_sigv4::uri_encode(&path, false));
        let q = jkbase_sigv4::canonical_query(&req.query, "");
        if !q.is_empty() {
            url.push('?');
            url.push_str(&q);
        }
        Ok((path, url))
    }

    async fn send_once(&self, req: &Req<'_>) -> Result<reqwest::Response> {
        let (path, url) = self.target(req)?;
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
        let http = match &req.body {
            Body::File { .. } => &self.http_files,
            _ => &self.http,
        };
        let mut rb = http
            .request(req.method.clone(), url)
            .header("authorization", auth)
            .header("x-amz-date", amzd)
            .header("x-amz-content-sha256", &req.payload_sha256);
        for (k, v) in &req.headers {
            rb = rb.header(*k, v.trim());
        }
        let resp = match &req.body {
            Body::Empty => rb.header("content-length", "0").send().await,
            Body::Bytes(b) => rb.body(b.clone()).send().await,
            Body::File { path, offset, len } => {
                use tokio::io::{AsyncReadExt, AsyncSeekExt};
                let mut f = tokio::fs::File::open(path).await?;
                f.seek(std::io::SeekFrom::Start(*offset)).await?;
                let progress = stall::Progress::new();
                let (moved, limit) = (progress.clone(), self.limit.clone());
                let chunks = tokio_util::io::ReaderStream::with_capacity(f.take(*len), 256 * 1024);
                let stream = chunks.then(move |chunk| {
                    let (moved, limit) = (moved.clone(), limit.clone());
                    async move {
                        limit
                            .take(chunk.as_ref().map_or(0, |c| c.len() as u64))
                            .await;
                        moved.made();
                        chunk
                    }
                });
                let rb = rb
                    .header("content-length", len.to_string())
                    .body(reqwest::Body::wrap_stream(stream));
                // The answer to an upload is short, and an error's text is read under the same
                // watch: the client has no timeout of its own.
                return progress
                    .watch(self.stall, async {
                        answered(rb.send().await.map_err(Error::Http)?).await
                    })
                    .await?;
            }
        };
        answered(resp.map_err(Error::Http)?).await
    }
}

/// `resp`, or the error it says.
async fn answered(resp: reqwest::Response) -> Result<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let text = body::prefix(resp, body::ERROR_MAX).await;
    Err(Error::api(status, &text))
}

/// Exponential, with jitter so a fleet of retries doesn't arrive in step: `first`, then
/// four times as long each time (250 ms, 1 s, 4 s, 16 s), each scaled by 0.5..1.5.
pub(crate) fn backoff(first: Duration, attempt: u32) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let base = first.as_millis() as u64 * 4u64.pow(attempt - 1);
    let r = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    Duration::from_millis(base / 2 + r % base.max(1))
}

/// Keys this crate will send. An empty key would address the bucket itself, and `.`/`..`
/// segments are collapsed by URL parsing, so what is sent would differ from what is signed.
fn check_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > 1024 || key.split('/').any(|s| s == "." || s == "..") {
        return Err(Error::Config(format!("unusable object key {key:?}")));
    }
    Ok(())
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
            "https://storage.jkbase.app./",
            "https://s3.example.com?x",
            "https://s3.example.com#x",
            "ftp://s3.example.com",
        ] {
            assert!(S3Client::new(cfg(bad)).is_err(), "{bad} must be refused");
        }
        // A default port is dropped from what is signed, as reqwest drops it from `Host`.
        assert_eq!(
            S3Client::new(cfg("https://h.example:443")).unwrap().host,
            "h.example"
        );
        assert_eq!(
            S3Client::new(cfg("https://h.example:8443/")).unwrap().host,
            "h.example:8443"
        );
        assert!(!format!("{:?}", cfg("https://x")).contains("SECRET"));
    }

    /// What is sent must parse back to exactly what was signed, for any key and version id.
    #[test]
    fn sent_urls_parse_back_to_the_signed_path_and_query() {
        let c = S3Client::new(cfg("https://s3.example.com:443")).unwrap();
        for key in [
            "o/abc",
            "a b+c%d=e&f",
            "ünï/çødé/🦀",
            "x//y",
            "/lead",
            "tail/",
            "a..b/.c/d.",
            "?#[]@!$'()*,;",
        ] {
            let req = Req {
                method: Method::GET,
                key: Some(key),
                query: vec![("versionId".into(), "3+/=ab.c~_-".into())],
                headers: vec![],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            };
            let (path, url) = c.target(&req).unwrap();
            let parsed = reqwest::Url::parse(&url).unwrap();
            assert_eq!(
                parsed.path(),
                jkbase_sigv4::uri_encode(&path, false),
                "{key}"
            );
            assert_eq!(
                parsed.query(),
                Some(jkbase_sigv4::canonical_query(&req.query, "").as_str())
            );
            assert_eq!(parsed.host_str(), Some("s3.example.com"));
        }
        for bad in ["", ".", "..", "a/../b", "./x", "a/."] {
            let req = Req {
                method: Method::DELETE,
                key: Some(bad),
                query: vec![],
                headers: vec![],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            };
            assert!(c.target(&req).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn long_multibyte_error_messages_are_cut_safely() {
        for pad in 295..305 {
            let msg = format!("{}{}", "a".repeat(pad), "é".repeat(50));
            let body = format!("<Error><Code>X</Code><Message>{msg}</Message></Error>");
            match Error::api(StatusCode::BAD_REQUEST, &body) {
                Error::Api { message, code, .. } => {
                    assert_eq!(code, "X");
                    assert_eq!(message.chars().count(), 300);
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(!Error::api(StatusCode::NOT_IMPLEMENTED, "").is_retryable());
        assert!(Error::api(StatusCode::SERVICE_UNAVAILABLE, "").is_retryable());
    }

    #[test]
    fn backoff_is_jittered_around_its_base() {
        for attempt in 1..=RETRIES {
            let base = 250 * 4u64.pow(attempt - 1);
            let w = backoff(FIRST_WAIT, attempt).as_millis() as u64;
            assert!(w >= base / 2 && w < base / 2 + base, "{attempt}: {w}");
        }
    }
}
