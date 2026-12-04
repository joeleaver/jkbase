//! Per-bucket CORS: anonymous browser preflights resolved from the presigned
//! credential, the owner-authenticated `?cors` subresource, and response stamping.

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use jkbase_objectstore::{ObjectError, ObjectStore, cors, cors_config_to_xml, parse_cors_config_xml};
use std::collections::HashMap;
use std::sync::Arc;

use super::request::is_valid_project_id;
use super::s3::{s3_access_denied, s3_error, xml_ok};
use super::{ObjectStoreService, ProjectEntry};
use jkbase_control::project_gate::ProjectWriteGuard;

impl ObjectStoreService {
    /// Answer a browser CORS preflight. Anonymous by design: we resolve WHICH bucket's
    /// (browser-facing, non-secret) policy applies from the presigned credential's
    /// access-key id — never verifying a signature (browsers can't sign the OPTIONS) and
    /// never touching object bytes. Fails closed (403, no `Access-Control-*`) on any
    /// miss, so the browser blocks the real request.
    pub(super) async fn handle_preflight(
        &self,
        bucket: &str,
        query: &[(String, String)],
        headers: &HashMap<String, String>,
    ) -> Response {
        // A real preflight carries Origin + Access-Control-Request-Method; a bare OPTIONS
        // is just an unauthenticated request → 403 like the fallback would give.
        let (Some(origin), Some(req_method)) = (
            headers.get("origin"),
            headers.get("access-control-request-method"),
        ) else {
            return s3_access_denied("anonymous requests are not allowed");
        };
        let Some((_gate, store)) = self.resolve_store_for_preflight(query).await else {
            return preflight_denied();
        };
        let cfg = match store.get_bucket_cors(bucket).await {
            Ok(Some(c)) => c,
            _ => return preflight_denied(),
        };
        let req_headers: Vec<String> = headers
            .get("access-control-request-headers")
            .map(|s| {
                s.split(',')
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        match cfg.match_preflight(origin, req_method, &req_headers) {
            Some(grant) => preflight_response(&grant),
            None => preflight_denied(),
        }
    }

    /// Resolve the project store a preflight targets from the presigned
    /// `X-Amz-Credential` (`<AKID>/<date>/<region>/<service>/aws4_request`). Applies the
    /// SAME owner re-bind as the authed path so an orphaned key can't resolve to a
    /// project a different tenant now owns. `None` (⇒ deny) when unresolvable. The caller
    /// holds the returned gate while it uses the store.
    async fn resolve_store_for_preflight(
        &self,
        query: &[(String, String)],
    ) -> Option<(ProjectWriteGuard, Arc<ObjectStore>)> {
        let cred = query.iter().find(|(k, _)| k == "X-Amz-Credential")?;
        let akid = cred.1.split('/').next()?;
        let key = self.control.lookup_access_key(akid).ok().flatten()?;
        // Opening a store can create its root: under the write gate, like any request
        // (P0-DEL-1), so a preflight can't recreate a root a delete just removed.
        let gate = self.enter_owned(&key.project_id, &key.tenant_id).await?;
        // An anonymous preflight must not create a store for a project that never used
        // storage (it has no bucket, so no CORS config, to grant anything from).
        let root = self.data_dir.join("objectstore").join(&key.project_id);
        if !is_valid_project_id(&key.project_id) || !tokio::fs::try_exists(&root).await.unwrap_or(false) {
            return None;
        }
        self.project_entry(&key.project_id)
            .await
            .ok()
            .map(|e| (gate, e.store.clone()))
    }

    /// CRUD the bucket's CORS config via the S3 `?cors` subresource. Owner-authenticated
    /// upstream; here we just parse/serialize the S3 XML and hit the engine.
    pub(super) async fn handle_bucket_cors(
        &self,
        method: &str,
        bucket: &str,
        entry: &ProjectEntry,
        req: Request,
    ) -> Response {
        // Reject a malformed bucket name up front with a proper 400 (using the engine's
        // own validator, so the rule can't drift) instead of a 500 buried in the
        // read/delete error arms below.
        if let Err(ObjectError::InvalidBucketName(_)) = entry.store.bucket_exists(bucket).await {
            return s3_error(
                StatusCode::BAD_REQUEST,
                "InvalidBucketName",
                "the specified bucket is not valid",
            );
        }
        match method {
            "GET" => match entry.store.get_bucket_cors(bucket).await {
                Ok(Some(cfg)) => xml_ok(cors_config_to_xml(&cfg)),
                Ok(None) => s3_error(
                    StatusCode::NOT_FOUND,
                    "NoSuchCORSConfiguration",
                    "the CORS configuration does not exist",
                ),
                Err(_) => s3_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalError",
                    "could not read CORS configuration",
                ),
            },
            "PUT" => {
                if !entry.store.bucket_exists(bucket).await.unwrap_or(false) {
                    return s3_error(
                        StatusCode::NOT_FOUND,
                        "NoSuchBucket",
                        "the specified bucket does not exist",
                    );
                }
                let bytes = match axum::body::to_bytes(req.into_body(), 64 * 1024).await {
                    Ok(b) => b,
                    Err(_) => {
                        return s3_error(
                            StatusCode::BAD_REQUEST,
                            "MalformedXML",
                            "CORS configuration body too large or unreadable",
                        );
                    }
                };
                let cfg = match parse_cors_config_xml(&String::from_utf8_lossy(&bytes)) {
                    Ok(c) => c,
                    Err(e) => return s3_error(StatusCode::BAD_REQUEST, "MalformedXML", &e),
                };
                match entry.store.put_bucket_cors(bucket, &cfg).await {
                    Ok(()) => StatusCode::OK.into_response(),
                    Err(_) => s3_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "InternalError",
                        "could not store CORS configuration",
                    ),
                }
            }
            "DELETE" => match entry.store.delete_bucket_cors(bucket).await {
                Ok(()) => StatusCode::NO_CONTENT.into_response(),
                Err(_) => s3_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalError",
                    "could not delete CORS configuration",
                ),
            },
            _ => s3_error(
                StatusCode::METHOD_NOT_ALLOWED,
                "MethodNotAllowed",
                "method not allowed on the ?cors subresource",
            ),
        }
    }
}

/// A denied preflight: 403 with NO `Access-Control-Allow-Origin`, so the browser
/// blocks the real request (the spec key is the header's absence, not the status).
fn preflight_denied() -> Response {
    (StatusCode::FORBIDDEN, Body::empty()).into_response()
}

fn preflight_response(grant: &cors::PreflightGrant) -> Response {
    let mut b = Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, &grant.allow_origin)
        .header(header::ACCESS_CONTROL_ALLOW_METHODS, &grant.allow_methods);
    if let Some(h) = &grant.allow_headers {
        b = b.header(header::ACCESS_CONTROL_ALLOW_HEADERS, h);
    }
    if let Some(age) = grant.max_age {
        b = b.header(header::ACCESS_CONTROL_MAX_AGE, age.to_string());
    }
    if grant.vary_origin {
        b = b.header(header::VARY, "Origin");
    }
    b.body(Body::empty())
        .unwrap_or_else(|_| StatusCode::NO_CONTENT.into_response())
}

/// Stamp `Access-Control-Allow-Origin` / `-Expose-Headers` (+ `Vary: Origin`) onto an
/// actual response for a matched origin.
pub(super) fn apply_actual_cors(h: &mut HeaderMap, grant: &cors::ActualGrant) {
    if let Ok(v) = HeaderValue::from_str(&grant.allow_origin) {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
    }
    if let Some(exp) = &grant.expose_headers
        && let Ok(v) = HeaderValue::from_str(exp)
    {
        h.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, v);
    }
    if grant.vary_origin {
        append_vary_origin(h);
    }
}

/// Add `Origin` to `Vary` without clobbering an existing value (so caches key the
/// origin-specific `Access-Control-Allow-Origin` correctly).
fn append_vary_origin(h: &mut HeaderMap) {
    match h.get(header::VARY).and_then(|v| v.to_str().ok()) {
        Some(cur) if cur.to_ascii_lowercase().split(',').any(|p| p.trim() == "origin") => {}
        Some(cur) => {
            if let Ok(v) = HeaderValue::from_str(&format!("{cur}, Origin")) {
                h.insert(header::VARY, v);
            }
        }
        None => {
            h.insert(header::VARY, HeaderValue::from_static("Origin"));
        }
    }
}
