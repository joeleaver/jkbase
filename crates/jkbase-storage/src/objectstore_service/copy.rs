//! Server-side copies at the front: who may ask for one, and what it is charged.
//!
//! The source is opened before anything is reserved and that version held to the end, so the
//! size reserved is the size written, whatever happens to the source's name meanwhile. It is
//! looked up in the store of the project whose key signed the request, so no name reaches
//! another project's.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use jkbase_control::project_gate::ProjectWriteGuard;
use jkbase_control::store::QuotaLimits;
use jkbase_objectstore::{CopyRequest, signed_only_header, sigv4};

use super::request::object_key;
use super::s3::{s3_access_denied, s3_error};
use super::slow::class::stamp_class;
use super::slow::read_meter::{ReadScope, in_scope, settle};
use super::{ObjectStoreService, ProjectEntry};

/// A copy's header the signature doesn't cover, refused as S3 does. A presigned URL signs none.
pub(super) fn refuse_unsigned(
    headers: &HeaderMap,
    authorization: Option<&str>,
) -> Option<Response> {
    let signed = authorization
        .and_then(sigv4::signed_headers)
        .unwrap_or_default();
    let mut names = headers.keys().map(|name| name.as_str());
    let name =
        names.find(|name| signed_only_header(name) && !signed.split(';').any(|s| s == *name))?;
    Some(s3_access_denied(&format!(
        "the header {name} must be signed"
    )))
}

fn draining() -> Response {
    s3_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "ServiceUnavailable",
        "the project is being deleted",
    )
}

impl ObjectStoreService {
    /// Open the copy `req` asks for, in the class the project's config gives its destination;
    /// also `req`, without its body and with that class.
    pub(super) async fn open_copy(
        &self,
        entry: &ProjectEntry,
        project_id: &str,
        gate: &ProjectWriteGuard,
        path: &str,
        query: &[(String, String)],
        req: Request,
    ) -> Result<(Request, CopyRequest), Response> {
        let (mut parts, body) = req.into_parts();
        let (bucket, key) = object_key(path)
            .ok_or_else(|| s3_error(StatusCode::BAD_REQUEST, "InvalidArgument", "no object key"))?;
        let class = self.effective_class(project_id, bucket, key, &parts.headers);
        // An unknown class is left for the engine to refuse.
        if let Some(class) = class.map_err(|refusal| refusal.s3())? {
            stamp_class(&mut parts.headers, class);
        }
        let query = query.iter().cloned().collect();
        let copy = tokio::select! {
            copy = CopyRequest::open(&entry.store, bucket, key, &query, &parts.headers, body) => copy,
            () = gate.draining() => Err(draining()),
        }?;
        Ok((Request::from_parts(parts, Body::empty()), copy))
    }

    /// Run `copy`, everything it writes being reserved. A slow source is charged here, last, as a
    /// GET of the same bytes is: its length up front, then what fetching it cost beyond that.
    pub(super) async fn run_copy(
        &self,
        project_id: &str,
        quota: &QuotaLimits,
        gate: &ProjectWriteGuard,
        copy: CopyRequest,
    ) -> Response {
        let scope = ReadScope::new(quota.slow_read_bytes_per_month);
        if !copy.source_class().is_standard() {
            if let Err(refusal) = self.charge_slow_read(project_id, quota, copy.size()) {
                return refusal.s3();
            }
            scope.lift_limit();
        }
        // Dropped with this future too, when the client goes away.
        let _settle = settle(scope.clone(), self.slow_months.clone(), project_id);
        tokio::select! {
            resp = in_scope(scope, copy.run()) => resp,
            () = gate.draining() => draining(),
        }
    }
}
