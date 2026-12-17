//! Multipart upload for files over the client's threshold (1 GiB by default). Each
//! part carries its own signed SHA-256 and Content-MD5; a failed upload is aborted so no
//! orphaned parts are billed.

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
        size: u64,
        class: StorageClass,
    ) -> Result<PutResult> {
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
        let text = resp.text().await.map_err(Error::Http)?;
        let upload_id = crate::xml::first_text(&text, "UploadId")
            .filter(|u| !u.is_empty())
            .ok_or_else(|| Error::Protocol("multipart create without an UploadId".into()))?;
        match self.upload_parts(key, path, size, &upload_id).await {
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
        size: u64,
        upload_id: &str,
    ) -> Result<String> {
        let mut etags = Vec::new();
        let mut offset = 0u64;
        let mut number = 1u32;
        while offset < size {
            let len = self.part_size.min(size - offset);
            let d = digest_file(path, offset, len).await?;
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
        let mut body = String::from("<CompleteMultipartUpload>");
        for (n, etag) in &etags {
            body.push_str(&format!(
                "<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag></Part>",
                crate::xml::escape(etag)
            ));
        }
        body.push_str("</CompleteMultipartUpload>");
        let d = crate::objects::digest_bytes(body.as_bytes());
        let resp = self
            .send(Req {
                method: Method::POST,
                key: Some(key),
                query: vec![("uploadId".into(), upload_id.to_string())],
                headers: vec![],
                payload_sha256: d.sha256_hex,
                body: Body::Bytes(Bytes::from(body)),
            })
            .await?;
        let version = version_of(resp.headers())?;
        // S3 can answer 200 to CompleteMultipartUpload and put the failure in the body.
        let text = resp.text().await.map_err(Error::Http)?;
        if crate::xml::first_text(&text, "Code").is_some() {
            return Err(Error::api(
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                &text,
            ));
        }
        Ok(version)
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
