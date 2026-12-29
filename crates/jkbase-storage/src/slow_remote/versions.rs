//! Deleting one copy for good. Targets are versioned buckets, where a delete without a version
//! only adds a delete marker and the bytes stay (and stay billed). So a copy is gone only when
//! no version of its name and no delete marker is left. It can have more versions than the one
//! an index row names: a retried PUT whose first answer was lost leaves a second, and a pending
//! row written before its upload (or left by a crash) names none at all. So the name is listed
//! and every version under it deleted, then listed again to check.
//!
//! A name is unique to one copy of one segment (`seg/<object_id>`, a random id), so deleting
//! all its versions can't take anything else's bytes.

use jkbase_s3::{Error, Result, S3Client};
use reqwest::StatusCode;

/// Versions one name may hold before we stop and ask an operator: a copy normally has one, a
/// few retried PUTs add a few. Thousands under one random name means something else is writing.
const MAX_VERSIONS: usize = 1000;
/// List-and-delete rounds before giving up for this pass (a later pass retries).
const ROUNDS: usize = 3;

/// A delete of something already gone: the outcome we wanted.
fn gone(e: &Error) -> bool {
    e.status() == Some(StatusCode::NOT_FOUND)
}

/// Delete every version and delete marker of `key` at `client`, `known` first (the version an
/// index row names, or empty). Returns how many versions were deleted. A name that is already
/// gone is success.
pub(crate) async fn delete_every_version(
    client: &S3Client,
    key: &str,
    known: &str,
) -> Result<usize> {
    let mut deleted = 0;
    if !known.is_empty() {
        match client.delete_version(key, known).await {
            Ok(()) => deleted += 1,
            Err(e) if gone(&e) => {}
            Err(e) => return Err(e),
        }
    }
    for _ in 0..ROUNDS {
        let left: Vec<_> = client
            .list_versions(key, MAX_VERSIONS)
            .await?
            .into_iter()
            .filter(|v| v.key == key)
            .collect();
        if left.is_empty() {
            return Ok(deleted);
        }
        for v in left {
            match client.delete_version(key, &v.version_id).await {
                Ok(()) => deleted += 1,
                Err(e) if gone(&e) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Err(Error::Protocol(format!(
        "{key}: versions still listed after {ROUNDS} rounds of deletes"
    )))
}
