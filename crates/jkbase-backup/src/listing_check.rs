//! What the provider holds, read in bulk: the listing check a copy's files pass before a
//! record names them, and the bucket's lock. A `HEAD` per file costs a request per file, which
//! at a million parts holds the one backup worker for hours; a listing costs a request per
//! 1000 bucket entries, and seeks past the ones a copy doesn't name
//! ([`jkbase_s3::S3Client::versions_of`]), so a sparse set costs no more than the `HEAD`s did.
//!
//! Both calls need a permission a key that only adds and reads lacks (`s3:ListBucketVersions`,
//! `s3:GetBucketObjectLockConfiguration`). A refusal is [`Error::Denied`], naming it and the
//! bucket: never a missing file, never a wrong lock.

use crate::record::FileRef;
use crate::transfer::Sender;
use crate::{Error, Result, names};
use jkbase_s3::{BucketLock, VersionKind};
use std::collections::HashSet;

/// Runs of the sorted names listed at once.
const STREAMS: usize = 16;

impl Sender {
    /// The files of `files` the provider doesn't hold at exactly the named version and size,
    /// found by listing `o/` (module docs). Empty means a record may name them.
    pub async fn check_listed<'a>(&self, files: &'a [FileRef]) -> Result<Vec<&'a FileRef>> {
        use futures_util::{StreamExt, TryStreamExt};
        let mut wanted: Vec<String> = files.iter().map(|f| names::object(&f.id)).collect();
        wanted.sort_unstable();
        wanted.dedup();
        let run = wanted.len().div_ceil(STREAMS).max(1);
        let s3 = &self.s3;
        let pages: Vec<Vec<jkbase_s3::VersionEntry>> =
            futures_util::stream::iter(wanted.chunks(run))
                .map(|keys| s3.versions_of(names::OBJECTS, keys))
                .buffer_unordered(STREAMS)
                .try_collect()
                .await
                .map_err(|e| self.denied(e, "s3:ListBucketVersions"))?;
        let held: HashSet<(String, String, u64)> = pages
            .into_iter()
            .flatten()
            .filter(|v| v.kind == VersionKind::Object)
            .map(|v| (v.key, v.version_id, v.size))
            .collect();
        Ok(files
            .iter()
            .filter(|f| {
                let k = (names::object(&f.id), f.version_id.clone(), f.sealed_size);
                !held.contains(&k)
            })
            .collect())
    }

    /// The bucket's Object Lock configuration, for the job's check before it sends.
    pub async fn bucket_lock(&self) -> Result<BucketLock> {
        let lock = self.s3.bucket_lock().await;
        lock.map_err(|e| self.denied(e, "s3:GetBucketObjectLockConfiguration"))
    }

    /// `e`, or [`Error::Denied`] naming `permission` if the provider refused the call. A 403
    /// with another code (a bad signature, an unknown key) is not a policy's.
    pub(crate) fn denied(&self, e: jkbase_s3::Error, permission: &'static str) -> Error {
        let policy = matches!(e.code(), None | Some("AccessDenied"));
        match e.status().map(|s| s.as_u16()) {
            Some(403) if policy => Error::Denied {
                bucket: self.bucket().to_string(),
                permission,
                source: e,
            },
            _ => Error::S3(e),
        }
    }
}
