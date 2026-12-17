//! Object reads and writes, always by exact version once written.

use crate::{Body, EMPTY_SHA256, Error, Req, Result, S3Client, StorageClass, is_not_found};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use bytes::Bytes;
use futures_util::StreamExt;
use md5::Md5;
use reqwest::Method;
use reqwest::header::HeaderMap;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek};
use std::ops::Range;
use std::path::Path;
use tokio::io::AsyncWriteExt;

/// Files up to this size go up in one PUT; larger ones as a multipart upload (S3 caps a
/// single PUT at 5 GiB; a smaller cap also bounds what a retry re-sends).
pub(crate) const SINGLE_PUT_MAX: u64 = 1 << 30;

/// What an upload created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutResult {
    /// The new version's id: what records name. Never empty.
    pub version_id: String,
    pub size: u64,
}

/// A version's metadata, from `HEAD` (no body read).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectHead {
    pub version_id: String,
    pub size: u64,
    pub last_modified: u64,
    pub storage_class: String,
    /// Object Lock mode and retain-until, if the version is locked.
    pub lock_mode: Option<String>,
    pub retain_until: Option<u64>,
}

pub(crate) struct Digests {
    pub md5_b64: String,
    pub sha256_hex: String,
}

pub(crate) fn digest_bytes(b: &[u8]) -> Digests {
    Digests {
        md5_b64: B64.encode(Md5::digest(b)),
        sha256_hex: jkbase_sigv4::sha256_hex(b),
    }
}

/// MD5 + SHA-256 of `len` bytes of `path` from `offset`, off the async runtime. Both are
/// sent and signed, so the provider stores exactly what we read (or refuses).
pub(crate) async fn digest_file(path: &Path, offset: u64, len: u64) -> Result<Digests> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<Digests> {
        let mut f = std::fs::File::open(&path)?;
        f.seek(std::io::SeekFrom::Start(offset))?;
        let mut r = f.take(len);
        let (mut md5, mut sha) = (Md5::new(), Sha256::new());
        let mut buf = vec![0u8; 1 << 20];
        let mut seen = 0u64;
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            md5.update(&buf[..n]);
            sha.update(&buf[..n]);
            seen += n as u64;
        }
        if seen != len {
            return Err(Error::Protocol(format!(
                "{} changed while uploading",
                path.display()
            )));
        }
        Ok(Digests {
            md5_b64: B64.encode(md5.finalize()),
            sha256_hex: sha.finalize().iter().map(|b| format!("{b:02x}")).collect(),
        })
    })
    .await
    .map_err(|e| Error::Protocol(format!("digest task: {e}")))?
}

pub(crate) fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

pub(crate) fn version_of(h: &HeaderMap) -> Result<String> {
    match header(h, "x-amz-version-id") {
        Some(v) if !v.is_empty() && v != "null" => Ok(v.to_string()),
        _ => Err(Error::Protocol(
            "no version id in the response: the bucket must have versioning on".into(),
        )),
    }
}

fn version_query(version_id: &str) -> Vec<(String, String)> {
    vec![("versionId".into(), version_id.to_string())]
}

impl S3Client {
    /// Upload `bytes` as a new version of `key`.
    pub async fn put_bytes(
        &self,
        key: &str,
        bytes: Bytes,
        class: StorageClass,
    ) -> Result<PutResult> {
        let d = digest_bytes(&bytes);
        let size = bytes.len() as u64;
        let resp = self
            .send(Req {
                method: Method::PUT,
                key: Some(key),
                query: vec![],
                headers: vec![
                    ("content-md5", d.md5_b64),
                    ("x-amz-storage-class", class.as_header().into()),
                ],
                payload_sha256: d.sha256_hex,
                body: Body::Bytes(bytes),
            })
            .await?;
        Ok(PutResult {
            version_id: version_of(resp.headers())?,
            size,
        })
    }

    /// Upload a local file as a new version of `key`, streaming it from disk. The file must
    /// not change during the upload (its digests are taken first and the provider checks them).
    pub async fn put_file(&self, key: &str, path: &Path, class: StorageClass) -> Result<PutResult> {
        let size = tokio::fs::metadata(path).await?.len();
        if size > self.multipart_above {
            return self.put_file_multipart(key, path, size, class).await;
        }
        let d = digest_file(path, 0, size).await?;
        let resp = self
            .send(Req {
                method: Method::PUT,
                key: Some(key),
                query: vec![],
                headers: vec![
                    ("content-md5", d.md5_b64),
                    ("x-amz-storage-class", class.as_header().into()),
                ],
                payload_sha256: d.sha256_hex,
                body: Body::File {
                    path: path.to_path_buf(),
                    offset: 0,
                    len: size,
                },
            })
            .await?;
        Ok(PutResult {
            version_id: version_of(resp.headers())?,
            size,
        })
    }

    /// Metadata of one version (`version_id`), or of the latest version when `None`. `None`
    /// when there is no such version (or the latest is a delete marker).
    pub async fn head(&self, key: &str, version_id: Option<&str>) -> Result<Option<ObjectHead>> {
        let query = version_id.map(version_query).unwrap_or_default();
        let resp = match self
            .send(Req {
                method: Method::HEAD,
                key: Some(key),
                query,
                headers: vec![],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            })
            .await
        {
            Ok(r) => r,
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let h = resp.headers();
        let size = header(h, "content-length")
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| Error::Protocol("HEAD without a content-length".into()))?;
        let last_modified =
            crate::time::from_http_date(header(h, "last-modified").unwrap_or_default())?;
        let retain_until = match header(h, "x-amz-object-lock-retain-until-date") {
            Some(d) => Some(crate::time::from_iso8601(d)?),
            None => None,
        };
        Ok(Some(ObjectHead {
            version_id: version_of(h)?,
            size,
            last_modified,
            storage_class: header(h, "x-amz-storage-class")
                .unwrap_or("STANDARD")
                .to_string(),
            lock_mode: header(h, "x-amz-object-lock-mode").map(str::to_string),
            retain_until,
        }))
    }

    /// Download one version to a new file at `dst` (written to a temp sibling, linked into
    /// place when complete; an existing `dst` is an `AlreadyExists` error). Returns its size. The size is checked against `content-length`; contents are
    /// the caller's to verify (they are sealed).
    pub async fn get_to_file(&self, key: &str, version_id: &str, dst: &Path) -> Result<u64> {
        let resp = self
            .send(Req {
                method: Method::GET,
                key: Some(key),
                query: version_query(version_id),
                headers: vec![],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            })
            .await?;
        let expect = resp.content_length();
        // Unique per call, so concurrent downloads to one destination can't share a temp file.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dst.with_file_name(format!(".jks3-{}-{seq}.part", std::process::id()));
        let mut f = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .await?;
        let mut got = 0u64;
        let mut stream = resp.bytes_stream();
        let res: Result<()> = async {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(Error::Http)?;
                got += chunk.len() as u64;
                f.write_all(&chunk).await?;
            }
            f.sync_all().await?;
            if expect.is_some_and(|e| e != got) {
                return Err(Error::Protocol(format!(
                    "short download: {got} of {expect:?} bytes"
                )));
            }
            // link(2), not rename: never replaces an existing file at `dst`.
            tokio::fs::hard_link(&tmp, dst).await?;
            Ok(())
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp).await;
        res.map(|()| got)
    }

    /// Read bytes `range` (end exclusive, non-empty) of one version.
    pub async fn get_range(&self, key: &str, version_id: &str, range: Range<u64>) -> Result<Bytes> {
        if range.start >= range.end {
            return Err(Error::Protocol("empty range".into()));
        }
        let resp = self
            .send(Req {
                method: Method::GET,
                key: Some(key),
                query: version_query(version_id),
                headers: vec![("range", format!("bytes={}-{}", range.start, range.end - 1))],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            })
            .await?;
        let partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let body = resp.bytes().await.map_err(Error::Http)?;
        let want = range.end - range.start;
        if body.len() as u64 != want || (!partial && range.start != 0) {
            return Err(Error::Protocol(format!(
                "asked for {want} bytes at {}, got {} (status partial: {partial})",
                range.start,
                body.len()
            )));
        }
        Ok(body)
    }

    /// Read a whole small version into memory (records, notes), refusing anything over `max`.
    pub async fn get_bytes(&self, key: &str, version_id: &str, max: u64) -> Result<Bytes> {
        let resp = self
            .send(Req {
                method: Method::GET,
                key: Some(key),
                query: version_query(version_id),
                headers: vec![],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            })
            .await?;
        if resp.content_length().is_some_and(|n| n > max) {
            return Err(Error::Protocol(format!("{key} is larger than {max} bytes")));
        }
        let mut out = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk.map_err(Error::Http)?);
            if out.len() as u64 > max {
                return Err(Error::Protocol(format!("{key} is larger than {max} bytes")));
            }
        }
        Ok(out.into())
    }

    /// Delete one exact version. There is deliberately no delete-by-key: that would only add
    /// a delete marker, and every deletion here is a decision about one named version.
    pub async fn delete_version(&self, key: &str, version_id: &str) -> Result<()> {
        if version_id.is_empty() {
            return Err(Error::Protocol(
                "refusing a delete without a version id".into(),
            ));
        }
        self.send(Req {
            method: Method::DELETE,
            key: Some(key),
            query: version_query(version_id),
            headers: vec![],
            payload_sha256: EMPTY_SHA256.into(),
            body: Body::Empty,
        })
        .await?;
        Ok(())
    }
}
