//! Per-project quota accounting: the TTL re-walk of the authoritative footprint and
//! the fail-CLOSED in-flight reservations for bytes, objects and buckets.

use axum::{http::StatusCode, response::Response};
use jkbase_control::store::QuotaLimits;
use std::sync::Arc;
use std::time::Instant;
use tracing::warn;

use super::s3::s3_error;
use super::{ObjectStoreService, ProjectEntry, QUOTA_TTL};

impl ObjectStoreService {
    /// Re-walk the project's authoritative on-disk footprint when the cached sample is
    /// stale, OFF the per-project lock (`spawn_blocking` for bytes + an async count
    /// walk), so one project's walk never blocks its own — or any other's — requests.
    ///
    /// Fail-CLOSED: if the count walk errors (a real IO fault on the store root),
    /// return an error response rather than adopt a zeroed base that would let writes
    /// slip past the object/bucket caps for a TTL window.
    async fn refresh_if_stale(
        &self,
        entry: &Arc<ProjectEntry>,
        project_id: &str,
    ) -> Result<(), Response> {
        let stale = { entry.usage.lock().unwrap().sampled_at.elapsed() > QUOTA_TTL };
        if !stale {
            return Ok(());
        }
        let dd = self.data_dir.clone();
        let pid = project_id.to_string();
        let bytes = match tokio::task::spawn_blocking(move || {
            // The RESERVED view: data disks at full size, so objects can't spend capacity the
            // project's guests can still fill without a host check.
            jkbase_common::storage::project_reserved_bytes(&dd, &pid)
        })
        .await
        {
            Ok(b) => b,
            // Fail CLOSED on a walk task failure (symmetric with the count walk below),
            // rather than adopt bytes=0 and let writes slip the byte cap.
            Err(e) => {
                warn!(project = %project_id, error = %e, "object store byte walk task failed");
                return Err(s3_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalError",
                    "quota check temporarily unavailable",
                ));
            }
        };
        let (buckets, objects) = match entry.store.usage_counts().await {
            Ok(c) => c,
            Err(e) => {
                warn!(project = %project_id, error = %e, "object store usage walk failed");
                return Err(s3_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalError",
                    "quota check temporarily unavailable",
                ));
            }
        };
        let mut u = entry.usage.lock().unwrap();
        // Re-check under the lock: don't clobber a fresher concurrent refresh.
        if u.sampled_at.elapsed() > QUOTA_TTL {
            u.base_bytes = bytes;
            u.base_objects = objects;
            u.base_buckets = buckets;
            u.reserved_bytes = 0;
            u.reserved_objects = 0;
            u.reserved_buckets = 0;
            u.sampled_at = Instant::now();
        }
        Ok(())
    }

    /// Reserve `len` bytes (and, when `adds_object`, one object) against the storage +
    /// object-count caps under the per-project lock. The reservation is added BEFORE
    /// the write and held until the next authoritative TTL re-walk, which resets it to
    /// the on-disk figures. This is a SOFT cap bounded by the TTL: a write that reserves
    /// while a concurrent re-walk is in flight can have its reservation reset before its
    /// bytes land in `base`, so a tenant's own concurrent writes can briefly overshoot
    /// by up to what lands within one ≤TTL window; the next walk reconciles it.
    pub(super) async fn refresh_and_reserve(
        &self,
        entry: &Arc<ProjectEntry>,
        project_id: &str,
        len: u64,
        adds_object: bool,
        quota: &QuotaLimits,
    ) -> Option<Response> {
        if let Err(resp) = self.refresh_if_stale(entry, project_id).await {
            return Some(resp);
        }
        let mut u = entry.usage.lock().unwrap();
        let projected_bytes = u
            .base_bytes
            .saturating_add(u.reserved_bytes)
            .saturating_add(len);
        // A write that adds no bytes (a same-or-smaller overwrite, CompleteMultipart) never grows
        // the footprint, so it passes even over the cap — as a non-growing deploy does. A project
        // can be over through no write of its own (a lowered quota, disks counted at full size).
        if len > 0 && projected_bytes > quota.storage_bytes_max {
            return Some(s3_error(
                StatusCode::INSUFFICIENT_STORAGE,
                "QuotaExceeded",
                &format!(
                    "storage quota exceeded: would use {projected_bytes} bytes (data disks count \
                     at their full size), cap is {}",
                    quota.storage_bytes_max
                ),
            ));
        }
        if adds_object {
            let projected_objs = u
                .base_objects
                .saturating_add(u.reserved_objects)
                .saturating_add(1);
            if projected_objs > quota.max_objects {
                return Some(s3_error(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "TooManyObjects",
                    &format!(
                        "object-count quota exceeded: would hold {projected_objs} objects, cap is {}",
                        quota.max_objects
                    ),
                ));
            }
            u.reserved_objects = u.reserved_objects.saturating_add(1);
        }
        u.reserved_bytes = u.reserved_bytes.saturating_add(len);
        None
    }

    /// Reserve one bucket against `max_buckets` under the per-project lock — closes the
    /// check-then-create race a raw `list_buckets` count would leave open (two
    /// concurrent creates both seeing room) and is fail-closed on the count walk.
    pub(super) async fn reserve_bucket(
        &self,
        entry: &Arc<ProjectEntry>,
        project_id: &str,
        quota: &QuotaLimits,
    ) -> Option<Response> {
        if let Err(resp) = self.refresh_if_stale(entry, project_id).await {
            return Some(resp);
        }
        let mut u = entry.usage.lock().unwrap();
        let projected = u
            .base_buckets
            .saturating_add(u.reserved_buckets)
            .saturating_add(1);
        if projected > quota.max_buckets {
            return Some(s3_error(
                StatusCode::CONFLICT,
                "TooManyBuckets",
                &format!("bucket quota exceeded: cap is {}", quota.max_buckets),
            ));
        }
        u.reserved_buckets = u.reserved_buckets.saturating_add(1);
        None
    }

    /// Release a byte/object reservation when the write didn't land (non-2xx),
    /// crediting it back instead of waiting out the TTL.
    pub(super) fn release_reservation(&self, entry: &ProjectEntry, len: u64, had_object: bool) {
        let mut u = entry.usage.lock().unwrap();
        u.reserved_bytes = u.reserved_bytes.saturating_sub(len);
        if had_object {
            u.reserved_objects = u.reserved_objects.saturating_sub(1);
        }
    }

    /// Release a bucket reservation when the create didn't land (non-2xx).
    pub(super) fn release_bucket_reservation(&self, entry: &ProjectEntry) {
        let mut u = entry.usage.lock().unwrap();
        u.reserved_buckets = u.reserved_buckets.saturating_sub(1);
    }

    /// Force the project's next quota check to re-walk (e.g. after a delete frees
    /// space/objects) so reclaimed capacity is credited promptly, not in ≤TTL.
    pub(super) fn invalidate_usage_sample(&self, entry: &ProjectEntry) {
        let mut u = entry.usage.lock().unwrap();
        u.sampled_at = Instant::now()
            .checked_sub(QUOTA_TTL)
            .unwrap_or_else(Instant::now);
    }
}
