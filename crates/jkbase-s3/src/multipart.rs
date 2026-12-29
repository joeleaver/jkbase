//! Multipart upload for files over the client's threshold (1 GiB by default). Each
//! part carries its own signed SHA-256 and Content-MD5; a failed upload is aborted, if the
//! key may do that. One dropped or cut off, or whose key may not, leaves its parts at the provider, billed
//! and in no listing of versions, until the bucket's own rule for unfinished uploads ends it.

use crate::objects::{PutResult, digest_file, version_of};
use crate::{Body, EMPTY_SHA256, Error, Req, Result, S3Client, StorageClass};
use bytes::Bytes;
use reqwest::Method;
use std::path::Path;

/// 256 MiB parts by default: 10,000 parts (S3's cap) is 2.5 TiB, and a retried part re-sends
/// at most this.
pub(crate) const PART: u64 = 256 << 20;
/// S3's cap on parts in one upload.
const MAX_PARTS: u64 = 10_000;

impl S3Client {
    pub(crate) async fn put_file_multipart(
        &self,
        key: &str,
        path: &Path,
        stamp: crate::objects::Stamp,
        class: StorageClass,
    ) -> Result<PutResult> {
        let size = stamp.len;
        if size.div_ceil(self.part_size) > MAX_PARTS {
            return Err(Error::Config(format!(
                "{size} bytes needs more than {MAX_PARTS} parts of {}",
                self.part_size
            )));
        }
        let resp = self
            .send(Req {
                method: Method::POST,
                key: Some(key),
                query: vec![("uploads".into(), String::new())],
                headers: vec![("x-amz-storage-class", class.as_header().into())],
                payload_sha256: EMPTY_SHA256.into(),
                body: Body::Empty,
            })
            .await?;
        let text = crate::body::capped_text(resp, crate::body::XML_MAX, "multipart create").await?;
        let upload_id = crate::xml::first_text(&text, "UploadId")
            .filter(|u| !u.is_empty())
            .ok_or_else(|| Error::Protocol("multipart create without an UploadId".into()))?;
        match self.upload_parts(key, path, &stamp, &upload_id).await {
            Ok(version_id) => Ok(PutResult { version_id, size }),
            Err(e) => {
                if let Err(abort) = self.abort_multipart(key, &upload_id).await {
                    tracing::warn!(error = %abort, key, "aborting a failed multipart upload failed");
                }
                Err(e)
            }
        }
    }

    async fn upload_parts(
        &self,
        key: &str,
        path: &Path,
        before: &crate::objects::Stamp,
        upload_id: &str,
    ) -> Result<String> {
        let size = before.len;
        let mut etags = Vec::new();
        let mut offset = 0u64;
        let mut number = 1u32;
        while offset < size {
            let len = self.part_size.min(size - offset);
            let d = digest_file(path, offset, len, &self.limit).await?;
            let resp = self
                .send(Req {
                    method: Method::PUT,
                    key: Some(key),
                    query: vec![
                        ("partNumber".into(), number.to_string()),
                        ("uploadId".into(), upload_id.to_string()),
                    ],
                    headers: vec![("content-md5", d.md5_b64)],
                    payload_sha256: d.sha256_hex,
                    body: Body::File {
                        path: path.to_path_buf(),
                        offset,
                        len,
                    },
                })
                .await?;
            let etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| Error::Protocol(format!("part {number} without an ETag")))?
                .to_string();
            etags.push((number, etag));
            offset += len;
            number += 1;
        }
        // Each part was checked on its own; a file changed between parts would mix old and
        // new bytes in one object, so refuse before completing it.
        before.unchanged(path).await?;
        self.complete_multipart(key, upload_id, &etags).await
    }

    /// Complete the upload. S3 may answer 200 and put a failure in the body; a transient one
    /// (`InternalError`, `SlowDown`) is retried like any other, while the upload still exists.
    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        etags: &[(u32, String)],
    ) -> Result<String> {
        let mut body = String::from("<CompleteMultipartUpload>");
        for (n, etag) in etags {
            body.push_str(&format!(
                "<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag></Part>",
                crate::xml::escape(etag)
            ));
        }
        body.push_str("</CompleteMultipartUpload>");
        let d = crate::objects::digest_bytes(body.as_bytes());
        let body = Bytes::from(body);
        let mut attempt = 0;
        loop {
            let resp = self
                .send(Req {
                    method: Method::POST,
                    key: Some(key),
                    query: vec![("uploadId".into(), upload_id.to_string())],
                    headers: vec![],
                    payload_sha256: d.sha256_hex.clone(),
                    body: Body::Bytes(body.clone()),
                })
                .await?;
            let headers = resp.headers().clone();
            let text =
                crate::body::capped_text(resp, crate::body::XML_MAX, "multipart complete").await?;
            if crate::xml::first_text(&text, "Code").is_none() {
                return version_of(&headers);
            }
            // Retried or not by its code alone (`InternalError` yes, `InvalidPart` no).
            let e = Error::api(reqwest::StatusCode::OK, &text);
            if !e.is_retryable() || attempt >= crate::RETRIES {
                return Err(e);
            }
            attempt += 1;
            tracing::debug!(error = %e, attempt, "multipart complete failed in a 200; retrying");
            tokio::time::sleep(crate::backoff(self.first_wait, attempt)).await;
        }
    }

    async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<()> {
        self.send(Req {
            method: Method::DELETE,
            key: Some(key),
            query: vec![("uploadId".into(), upload_id.to_string())],
            headers: vec![],
            payload_sha256: EMPTY_SHA256.into(),
            body: Body::Empty,
        })
        .await?;
        Ok(())
    }
}
