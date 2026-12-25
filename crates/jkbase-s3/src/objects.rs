//! Object reads and writes, always by exact version once written.

use crate::{Body, EMPTY_SHA256, Error, Req, Result, S3Client, StorageClass, is_not_found};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use bytes::Bytes;
use futures_util::StreamExt;
use jkbase_pace::ReadLimit;
use jkbase_pace::scratch::{self, ScratchFile};
use md5::Md5;
use reqwest::Method;
use reqwest::header::HeaderMap;
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::AtomicU64;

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
pub(crate) async fn digest_file(
    path: &Path,
    offset: u64,
    len: u64,
    limit: &ReadLimit,
) -> Result<Digests> {
    let path = path.to_path_buf();
    let (limit, _wanted) = limit.while_wanted();
    tokio::task::spawn_blocking(move || -> Result<Digests> {
        let mut f = std::fs::File::open(&path)?;
        f.seek(std::io::SeekFrom::Start(offset))?;
        let mut r = limit.reader(f.take(len));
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

/// A file's size and modification time, to notice it changing under an upload.
pub(crate) struct Stamp {
    pub(crate) len: u64,
    modified: Option<std::time::SystemTime>,
}

impl Stamp {
    pub(crate) async fn of(path: &Path) -> Result<Self> {
        let m = tokio::fs::metadata(path).await?;
        Ok(Self {
            len: m.len(),
            modified: m.modified().ok(),
        })
    }

    pub(crate) async fn unchanged(&self, path: &Path) -> Result<()> {
        let now = Self::of(path).await?;
        if now.len != self.len || now.modified != self.modified {
            return Err(Error::Protocol(format!(
                "{} changed while uploading",
                path.display()
            )));
        }
        Ok(())
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(std::io::Error::other)?
}

/// Removes a download's temp file however the download ends, cancellation included.
struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = scratch::remove(&self.0);
    }
}

/// A temp name beside `dst` that no other call, process or earlier crash will have used.
fn temp_beside(dst: &Path) -> std::path::PathBuf {
    use std::hash::{BuildHasher, Hasher};
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let r = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    dst.with_file_name(format!(".jks3-{}-{seq}-{r:016x}.part", std::process::id()))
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
        let stamp = Stamp::of(path).await?;
        let size = stamp.len;
        if size > self.multipart_above {
            // The same stamp: a file that changes from here on is caught before completion.
            return self.put_file_multipart(key, path, stamp, class).await;
        }
        let d = digest_file(path, 0, size, &self.limit).await?;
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
        stamp.unchanged(path).await?;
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

    /// Download one version, which must be exactly `size` bytes (from its record or a
    /// listing), to a new file at `dst`: written to a temp sibling, linked into place when
    /// complete (an existing `dst` is an `AlreadyExists` error), removed on any failure or
    /// cancellation. Contents are the caller's to verify (they are sealed). Never synced
    /// ([`jkbase_pace::scratch`]): it is what the caller checks and opens now, and makes anything
    /// kept from; after a crash it is downloaded anew.
    pub async fn get_to_file(
        &self,
        key: &str,
        version_id: &str,
        dst: &Path,
        size: u64,
    ) -> Result<()> {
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
        let wrong = |got: &dyn std::fmt::Display| {
            Error::Protocol(format!("{key}: expected {size} bytes, provider sent {got}"))
        };
        if let Some(n) = resp.content_length().filter(|n| *n != size) {
            return Err(wrong(&n));
        }
        let tmp = TempFile(temp_beside(dst));
        let at = tmp.0.clone();
        let mut f = blocking(move || Ok(ScratchFile::of(scratch::create(&at)?))).await?;
        let mut got = 0u64;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(Error::Http)?;
            got += chunk.len() as u64;
            if got > size {
                return Err(wrong(&format!("more than {got}")));
            }
            self.limit.take(chunk.len() as u64).await;
            f = blocking(move || {
                f.write_all(&chunk)?;
                Ok(f)
            })
            .await?;
        }
        if got != size {
            return Err(wrong(&got));
        }
        // link(2), not rename: never replaces an existing file at `dst`.
        let dst = dst.to_path_buf();
        blocking(move || scratch::link(&tmp.0, &dst)).await?;
        Ok(())
    }

    /// Read bytes `range` (end exclusive, non-empty) of one version.
    pub async fn get_range(&self, key: &str, version_id: &str, range: Range<u64>) -> Result<Bytes> {
        self.get_range_counted(key, version_id, range, &AtomicU64::new(0))
            .await
    }

    /// [`get_range`](Self::get_range), adding each body byte to `received` as it arrives: what
    /// the provider sent (and bills) is known even when the read fails part-way or the future is
    /// dropped before it finishes.
    pub async fn get_range_counted(
        &self,
        key: &str,
        version_id: &str,
        range: Range<u64>,
        received: &AtomicU64,
    ) -> Result<Bytes> {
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
        let want = range.end - range.start;
        let partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        if partial {
            // The provider must say it sent the bytes asked for, not others of the same length.
            let expect = format!("bytes {}-{}/", range.start, range.end - 1);
            if !header(resp.headers(), "content-range").is_some_and(|v| v.starts_with(&expect)) {
                return Err(Error::Protocol(format!("{key}: 206 for the wrong range")));
            }
        } else if range.start != 0 {
            return Err(Error::Protocol(format!(
                "{key}: range ignored at {}",
                range.start
            )));
        }
        // A whole object sent in place of a range is refused once it passes `want`, unread.
        let body = crate::body::capped_counted(resp, want, key, received).await?;
        if body.len() as u64 != want {
            return Err(Error::Protocol(format!(
                "{key}: asked for {want} bytes at {}, got {}",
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
        crate::body::capped(resp, max, key).await
    }

    /// Delete one exact version. There is deliberately no delete-by-key: that would only add
    /// a delete marker, and every deletion here is a decision about one named version.
    pub async fn delete_version(&self, key: &str, version_id: &str) -> Result<()> {
        if version_id.is_empty() || version_id == "null" {
            return Err(Error::Protocol(
                "refusing a delete without a real version id".into(),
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
