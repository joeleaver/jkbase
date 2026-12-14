//! Per-project quota accounting: the TTL re-walk of the authoritative footprint and
//! the fail-CLOSED in-flight reservations for bytes, objects and buckets.

use axum::{http::StatusCode, response::Response};
use jkbase_control::store::QuotaLimits;
use std::sync::Arc;
use std::time::Instant;
use tracing::{info, warn};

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
        let (stale, epoch) = {
            let u = entry.usage.lock().unwrap();
            (u.sampled_at.elapsed() > QUOTA_TTL, u.epoch)
        };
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
        entry.usage.lock().unwrap().adopt_walk(epoch, bytes, objects, buckets);
        Ok(())
    }

    /// Reserve `len` bytes (and, when `adds_object`, one object) against the storage +
    /// object-count caps under the per-project lock. The reservation is added BEFORE
    /// the write and held until the next authoritative TTL re-walk, which resets it to
    /// the on-disk figures. This is a SOFT cap bounded by the TTL: a write that reserves
    /// while a concurrent re-walk is in flight can have its reservation reset before its
    /// bytes land in `base`, so a tenant's own concurrent writes can briefly overshoot
    /// by up to what lands within one ≤TTL window; the next walk reconciles it.
    ///
    /// A write refused for the STORAGE cap that would fit without the project's per-target
    /// build caches sheds them (design §2.3: rebuildable, so they never cost a write), forces a
    /// re-walk, and is checked once more; only then refused.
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
        let projected = match try_reserve(entry, len, adds_object, quota) {
            Reserved::Yes => return None,
            Reserved::No(resp) => return Some(resp),
            Reserved::OverStorage(projected) => projected,
        };
        if !self
            .shed_layer_caches(entry, project_id, projected, quota)
            .await
        {
            return Some(storage_refusal(projected, quota));
        }
        if let Err(resp) = self.refresh_if_stale(entry, project_id).await {
            return Some(resp);
        }
        match try_reserve(entry, len, adds_object, quota) {
            Reserved::Yes => None,
            Reserved::No(resp) => Some(resp),
            Reserved::OverStorage(projected) => Some(storage_refusal(projected, quota)),
        }
    }

    /// Drop `project_id`'s per-target build caches when a write projected at `projected` bytes
    /// fits `quota` without them, and force the next check to re-walk. `true` when any went.
    ///
    /// Never waits on a cache a build holds (`LayerCaches::drop_idle`): this request holds the
    /// project's write gate, which delete drains, and a build holds its cache lock for minutes.
    /// Skipping can't deadlock or stall either, and a skipped cache's promotion keeps it only if
    /// the quota allows. Nothing here is held across the await but the gate, which no build takes.
    async fn shed_layer_caches(
        &self,
        entry: &ProjectEntry,
        project_id: &str,
        projected: u64,
        quota: &QuotaLimits,
    ) -> bool {
        let Some(caches) = &self.layer_caches else {
            return false;
        };
        let held = caches.footprint_bytes(project_id);
        // Shed only for a write it lets through: a cold rebuild buys a refusal nothing.
        if held == 0 || projected.saturating_sub(held) > quota.storage_bytes_max {
            return false;
        }
        let dropped = caches.drop_idle(project_id).await;
        info!(project = %project_id, dropped, held, projected, cap = quota.storage_bytes_max,
              "object write over the storage quota: per-target build caches shed");
        if dropped == 0 {
            return false;
        }
        self.invalidate_usage_sample(entry);
        true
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
        u.epoch = u.epoch.wrapping_add(1);
        u.sampled_at = Instant::now()
            .checked_sub(QUOTA_TTL)
            .unwrap_or_else(Instant::now);
    }
}

/// What [`try_reserve`] made of a write.
enum Reserved {
    Yes,
    /// Over the storage cap, at this projected footprint: the caller may shed caches and retry.
    OverStorage(u64),
    /// Refused for another cap; shedding caches can't help.
    No(Response),
}

/// Check `len` bytes (and maybe one object) against the caps on the current sample and, if both
/// fit, reserve them — all under one hold of the per-project lock.
fn try_reserve(entry: &ProjectEntry, len: u64, adds_object: bool, quota: &QuotaLimits) -> Reserved {
    let mut u = entry.usage.lock().unwrap();
    let projected_bytes = u
        .base_bytes
        .saturating_add(u.reserved_bytes)
        .saturating_add(len);
    let projected_objs = u
        .base_objects
        .saturating_add(u.reserved_objects)
        .saturating_add(1);
    let objects_over = adds_object && projected_objs > quota.max_objects;
    // A write that adds no bytes (a same-or-smaller overwrite, CompleteMultipart) never grows
    // the footprint, so it passes even over the cap — as a non-growing deploy does. A project
    // can be over through no write of its own (a lowered quota, disks counted at full size).
    if len > 0 && projected_bytes > quota.storage_bytes_max {
        // Over the object count too: shedding caches couldn't let it through.
        if objects_over {
            return Reserved::No(storage_refusal(projected_bytes, quota));
        }
        return Reserved::OverStorage(projected_bytes);
    }
    if objects_over {
        return Reserved::No(s3_error(
            StatusCode::INSUFFICIENT_STORAGE,
            "TooManyObjects",
            &format!(
                "object-count quota exceeded: would hold {projected_objs} objects, cap is {}",
                quota.max_objects
            ),
        ));
    }
    if adds_object {
        u.reserved_objects = u.reserved_objects.saturating_add(1);
    }
    u.reserved_bytes = u.reserved_bytes.saturating_add(len);
    Reserved::Yes
}

fn storage_refusal(projected_bytes: u64, quota: &QuotaLimits) -> Response {
    s3_error(
        StatusCode::INSUFFICIENT_STORAGE,
        "QuotaExceeded",
        &format!(
            "storage quota exceeded: would use {projected_bytes} bytes (data disks count at their \
             full size), cap is {}",
            quota.storage_bytes_max
        ),
    )
}

impl super::Usage {
    /// Install a finished walk's figures, taken when the sample's epoch was `epoch`.
    ///
    /// A fresher concurrent refresh is never clobbered. A walk that an invalidation overtook
    /// (a delete or a cache shed landed while it ran) is still adopted: it can only OVER-count
    /// what has since been freed, so it is a safe base, and refusing it would leave the older
    /// sample in force for as long as deletes keep landing mid-walk, unboundedly stale. It is
    /// installed still stale, though, so the next check walks again and credits the freed space.
    pub(super) fn adopt_walk(&mut self, epoch: u64, bytes: u64, objects: u64, buckets: u64) {
        if self.sampled_at.elapsed() <= QUOTA_TTL {
            return;
        }
        self.base_bytes = bytes;
        self.base_objects = objects;
        self.base_buckets = buckets;
        self.reserved_bytes = 0;
        self.reserved_objects = 0;
        self.reserved_buckets = 0;
        if self.epoch == epoch {
            self.sampled_at = Instant::now();
        }
    }
}
