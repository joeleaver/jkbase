//! The SigV4 path's slow-tier gate on writes: a PUT or multipart initiate takes its effective
//! class (stamped on the request for the engine) and, when slow, reserves its declared length
//! (initiate: nothing yet, but room is required) against the owner's budget; a complete of a
//! slow upload reserves every byte its parts staged. Uploading a part is not charged: its bytes
//! sit in staging, on our disk and under the storage quota, until a complete makes them slow.

use axum::extract::Request;
use jkbase_control::store::QuotaLimits;

use super::budget::SlowReservation;
use super::class::stamp_class;
use super::reads::check_presign_life;
use super::{SigReq, SlowRefusal};
use crate::objectstore_service::request::{
    is_complete_multipart, is_create_multipart, is_object_write, is_upload_part, object_key,
    write_len,
};
use crate::objectstore_service::{ObjectStoreService, ProjectEntry};

impl ObjectStoreService {
    /// `Ok(Some(hold))` for a slow write that fits; `Ok(None)` for anything else.
    pub(in crate::objectstore_service) async fn slow_write_gate(
        &self,
        entry: &ProjectEntry,
        project_id: &str,
        tenant: &str,
        sig: SigReq<'_>,
        quota: &QuotaLimits,
        req: &mut Request,
    ) -> Result<Option<SlowReservation>, SlowRefusal> {
        let SigReq {
            method,
            path,
            query,
            is_presigned,
        } = sig;
        let Some((bucket, key)) = object_key(path) else {
            return Ok(None);
        };
        let initiate = is_create_multipart(method, query);
        let bytes = if initiate {
            0
        } else if is_object_write(method, path) && !is_upload_part(query) {
            // A missing length is refused by the storage gate next; charge nothing here.
            write_len(req).unwrap_or(0)
        } else if is_complete_multipart(method, query) {
            let Some((_, uid)) = query.iter().find(|(k, _)| k == "uploadId") else {
                return Ok(None);
            };
            // An unknown upload is the engine's to answer (NoSuchUpload).
            return match entry.store.upload_tier(bucket, uid).await {
                Ok((class, staged)) if !class.is_standard() => self
                    .charge_slow_write(project_id, tenant, staged, query, is_presigned, quota)
                    .await
                    .map(Some),
                _ => Ok(None),
            };
        } else {
            return Ok(None);
        };
        let class = match self.effective_class(project_id, bucket, key, req.headers())? {
            Some(c) if !c.is_standard() => c,
            _ => return Ok(None),
        };
        let hold = self
            .charge_slow_write(project_id, tenant, bytes, query, is_presigned, quota)
            .await?;
        stamp_class(req.headers_mut(), class);
        Ok(Some(hold))
    }

    async fn charge_slow_write(
        &self,
        project_id: &str,
        tenant: &str,
        bytes: u64,
        query: &[(String, String)],
        is_presigned: bool,
        quota: &QuotaLimits,
    ) -> Result<SlowReservation, SlowRefusal> {
        if is_presigned {
            check_presign_life(query)?;
        }
        self.reserve_slow(project_id, Some(tenant), bytes, quota)
            .await
    }
}
