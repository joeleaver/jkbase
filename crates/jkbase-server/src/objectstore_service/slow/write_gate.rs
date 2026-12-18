//! The SigV4 path's slow-tier gate on writes: a PUT or multipart initiate takes its effective
//! class (stamped on the request for the engine) and, when slow, reserves its declared length
//! (initiate: nothing yet, but room is required) against the owner's budget; a complete of a
//! slow upload reserves every byte its parts staged, and the engine's commit refuses a slow
//! object larger than that ([`SlowAllowance`]). Uploading a part is not charged: its bytes
//! sit in staging, on our disk and under the storage quota, until a complete makes them slow.

use axum::extract::Request;
use axum::http::StatusCode;
use jkbase_control::store::QuotaLimits;
use jkbase_objectstore::{ObjectError, SlowAllowance};

use super::budget::SlowReservation;
use super::class::stamp_class;
use super::reads::check_presign_life;
use super::{SigReq, SlowRefusal};
use crate::objectstore_service::request::now_secs;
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
            return self
                .slow_complete_gate(entry, project_id, tenant, bucket, sig, quota, req)
                .await;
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

    /// CompleteMultipartUpload: charge a slow upload every byte its parts staged, and tell the
    /// engine that figure ([`SlowAllowance`]) — or 0 for an upload read as standard — so its
    /// commit refuses a slow object any larger. The engine thereby checks the upload it
    /// actually completes, whatever this read saw, and a part landing after this read can't
    /// add uncharged bytes. (`uploadId` is never repeated here: the front refused that.)
    #[allow(clippy::too_many_arguments)] // the gate's inputs, passed through
    async fn slow_complete_gate(
        &self,
        entry: &ProjectEntry,
        project_id: &str,
        tenant: &str,
        bucket: &str,
        sig: SigReq<'_>,
        quota: &QuotaLimits,
        req: &mut Request,
    ) -> Result<Option<SlowReservation>, SlowRefusal> {
        let Some((_, uid)) = sig.query.iter().find(|(k, _)| k == "uploadId") else {
            return Ok(None);
        };
        let (class, staged) = entry
            .store
            .upload_tier(bucket, uid)
            .await
            .map_err(upload_refusal)?;
        if class.is_standard() {
            req.extensions_mut().insert(SlowAllowance(0));
            return Ok(None);
        }
        let hold = self
            .charge_slow_write(
                project_id,
                tenant,
                staged,
                sig.query,
                sig.is_presigned,
                quota,
            )
            .await?;
        req.extensions_mut().insert(SlowAllowance(staged));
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
            check_presign_life(query, now_secs())?;
        }
        self.reserve_slow(project_id, Some(tenant), bytes, quota)
            .await
    }
}

/// A complete whose upload can't be read is refused, never let through uncharged: an unknown
/// upload or bucket as the engine would answer it, anything else as retryable.
fn upload_refusal(e: ObjectError) -> SlowRefusal {
    let code = match e {
        ObjectError::NoSuchUpload(_) => "NoSuchUpload",
        ObjectError::NoSuchBucket(_) => "NoSuchBucket",
        ObjectError::InvalidBucketName(_) => "InvalidBucketName",
        ObjectError::InvalidArgument(_) => "InvalidArgument",
        e => {
            tracing::warn!(error = %e, "slow tier: upload unreadable; complete refused");
            return SlowRefusal::unavailable("the upload can't be checked; try again later");
        }
    };
    let status = match code {
        "NoSuchUpload" | "NoSuchBucket" => StatusCode::NOT_FOUND,
        _ => StatusCode::BAD_REQUEST,
    };
    SlowRefusal {
        status,
        code,
        msg: e.to_string(),
    }
}
