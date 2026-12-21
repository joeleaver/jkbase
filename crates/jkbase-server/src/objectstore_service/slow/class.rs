//! Which class a write lands in. Slow when the client asks for it (`x-amz-storage-class:
//! STANDARD_IA`) OR the project's committed slow set covers the bucket/key: the config forces
//! slow, a client can't opt a slow prefix back out onto local disk and the standard quota.

use axum::http::{HeaderMap, HeaderValue};
use jkbase_objectstore::StorageClass;
use tracing::warn;

use super::SlowRefusal;
use crate::objectstore_service::ObjectStoreService;

/// The S3 header naming a write's class.
pub(in crate::objectstore_service) const STORAGE_CLASS_HEADER: &str = "x-amz-storage-class";

impl ObjectStoreService {
    /// The class a write of `bucket/key` takes, given its request headers. `Ok(None)`: the
    /// header names a class the engine refuses (`InvalidStorageClass`), so leave it to answer.
    /// A slow set that can't be read refuses the write rather than fall back to standard (a
    /// silent fallback would put a tenant's slow writes on local disk unnoticed).
    pub(in crate::objectstore_service) fn effective_class(
        &self,
        project_id: &str,
        bucket: &str,
        key: &str,
        headers: &HeaderMap,
    ) -> Result<Option<StorageClass>, SlowRefusal> {
        let asked = match headers.get(STORAGE_CLASS_HEADER) {
            None => StorageClass::Standard,
            Some(v) => match v.to_str().ok().and_then(StorageClass::from_s3) {
                Some(c) => c,
                None => return Ok(None),
            },
        };
        if !asked.is_standard() {
            return Ok(Some(asked));
        }
        match self.control.project_slow_set(project_id) {
            Ok(set) if set.is_slow(bucket, key) => Ok(Some(StorageClass::StandardIa)),
            Ok(_) => Ok(Some(StorageClass::Standard)),
            Err(e) => {
                warn!(project = %project_id, error = %e, "slow set unreadable; write refused");
                Err(SlowRefusal::unavailable(
                    "the project's storage configuration can't be read; try again later",
                ))
            }
        }
    }
}

/// Stamp the effective class on the request the engine will read (after SigV4 verified the
/// original: the engine never re-verifies).
pub(in crate::objectstore_service) fn stamp_class(headers: &mut HeaderMap, class: StorageClass) {
    headers.insert(
        STORAGE_CLASS_HEADER,
        HeaderValue::from_static(class.as_s3()),
    );
}
