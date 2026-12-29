//! The Bearer-authenticated console object API (`/_console/*`): its CORS layer,
//! owner-scoped auth, and the JSON handlers the console's Storage tab drives.

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;
use jkbase_control::store::DEFAULT_QUOTA;
use jkbase_objectstore::{ObjectError, PutOptions, conditional_header};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::io::StreamReader;
use tower_http::cors::CorsLayer;
use tracing::warn;

use super::request::{limit_body, parse_query, write_len};
use super::{ObjectStoreService, ProjectEntry};
use jkbase_control::project_gate::ProjectWriteGuard;

impl ObjectStoreService {
    /// CORS for the Bearer console API: allow the platform's console origins (mirrors
    /// the control plane's allowlist) to call the `_console/*` object endpoints with
    /// the session Bearer token. The token rides the `Authorization` header (not a
    /// cookie), so no credentialed-CORS is needed.
    pub(super) fn console_cors(&self) -> CorsLayer {
        let domain = self
            .public_host
            .strip_prefix("storage.")
            .unwrap_or(&self.public_host);
        let origins = [
            format!("https://console.{domain}"),
            format!("https://{domain}"),
            format!("https://www.{domain}"),
            "http://localhost:3000".to_string(),
        ];
        let allow: Vec<HeaderValue> = origins.iter().filter_map(|o| o.parse().ok()).collect();
        CorsLayer::new()
            .allow_origin(allow)
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::DELETE,
                Method::OPTIONS,
            ])
            .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
            .max_age(Duration::from_secs(86400))
    }

    /// Authenticate a console (Bearer) request and resolve the OWNED project's store.
    /// Mirrors the SigV4 path's owner re-check and fails closed: a bad/absent token is
    /// 401, one that was not checked 429 or 503 (`jkbase_control::sign_in`); a project that is
    /// absent OR owned by a different tenant is 404 (never 403), so the API can't be used to
    /// probe another tenant's project ids. Returns the project's write gate (hold it until the
    /// last write) and store entry, or a JSON error `Response` to return verbatim.
    // The Err is a ready-to-return `Response` (the file's pattern for fail-closed
    // handler helpers); boxing it would only churn the 7 call sites.
    #[allow(clippy::result_large_err)]
    async fn console_auth(
        &self,
        headers: &HeaderMap,
        project_id: &str,
    ) -> std::result::Result<(ProjectWriteGuard, Arc<ProjectEntry>), Response> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| json_error(StatusCode::UNAUTHORIZED, "missing bearer token"))?;
        let found = match self.control.sign_in(headers, token).await {
            Ok(found) => found,
            Err(not_checked) => return Err(not_checked.into_response()),
        };
        let tenant = match found {
            Ok(Some((tenant, _))) => tenant,
            Ok(None) => return Err(json_error(StatusCode::UNAUTHORIZED, "invalid token")),
            Err(e) => {
                warn!(error = %e, "console: authenticate failed");
                return Err(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "auth unavailable",
                ));
            }
        };
        // Under the project's write gate, held by the caller to the end of the request
        // (P0-DEL-1; see the module docs).
        let Some(gate) = self.enter_owned(project_id, &tenant.id).await else {
            return Err(json_error(StatusCode::NOT_FOUND, "project not found"));
        };
        let entry = self.project_entry(project_id).await.map_err(|e| {
            warn!(project = %project_id, error = %e, "console: object store open failed");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "object store unavailable",
            )
        })?;
        Ok((gate, entry))
    }
}

// ============================================================================
// Console object API (`/_console/*`) — Bearer-authenticated, owner-scoped, JSON.
// Reuses this service's per-project store isolation + quota machinery; the control
// plane never touches the store. Errors are JSON (`{"error": ...}`) to match the
// control plane's shape so the console's `api()` helper reads them uniformly.
// ============================================================================

fn json_error(status: StatusCode, msg: &str) -> Response {
    (status, Json(serde_json::json!({ "error": msg }))).into_response()
}

/// 500 for an unexpected engine error: log the detail server-side, return a generic
/// body. Avoids echoing internal error strings (e.g. `CorruptMeta(<key>)`, raw IO
/// errors) back over the wire.
fn console_internal(op: &str, e: impl std::fmt::Display) -> Response {
    warn!(op, error = %e, "console object api: internal error");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

/// Convert a quota-reservation `Response` (built as S3 XML by the shared helpers)
/// into the console's JSON error shape, preserving the status.
fn reservation_json_error(resp: Response) -> Response {
    let status = resp.status();
    let msg = match status {
        StatusCode::CONFLICT => "bucket quota exceeded",
        StatusCode::INSUFFICIENT_STORAGE => "storage or object-count quota exceeded",
        _ => "quota check temporarily unavailable",
    };
    json_error(status, msg)
}

/// Reduce an object key to a safe `Content-Disposition` filename: basename only,
/// with anything outside a conservative allowlist replaced by `_`, so a crafted key
/// can never inject CR/LF or quotes into the response header.
fn sanitize_filename(key: &str) -> String {
    let base = key.rsplit('/').next().unwrap_or(key);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "download".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(serde::Deserialize)]
pub(super) struct CreateBucketReq {
    name: String,
}

pub(super) async fn console_list_buckets(
    State(svc): State<Arc<ObjectStoreService>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (_gate, entry) = match svc.console_auth(&headers, &id).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    match entry.store.list_buckets().await {
        Ok(buckets) => Json(serde_json::json!({
            "buckets": buckets.into_iter()
                .map(|name| serde_json::json!({ "name": name }))
                .collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => console_internal("object api", e),
    }
}

pub(super) async fn console_create_bucket(
    State(svc): State<Arc<ObjectStoreService>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<CreateBucketReq>,
) -> Response {
    let (_gate, entry) = match svc.console_auth(&headers, &id).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    let name = req.name.trim().to_string();
    let quota = svc.control.get_quota(&id).unwrap_or(DEFAULT_QUOTA);
    // Reserve the bucket slot under the per-project lock (closes the create race).
    // Skip the reservation for an idempotent re-create of an EXISTING bucket, so it
    // returns 409 BucketAlreadyExists from the engine instead of 409 TooManyBuckets
    // when at the cap (residual #3).
    let mut reserved = false;
    if !entry.store.bucket_exists(&name).await.unwrap_or(false) {
        if let Some(resp) = svc.reserve_bucket(&entry, &id, &quota).await {
            return reservation_json_error(resp);
        }
        reserved = true;
    }
    let res = entry.store.create_bucket(&name).await;
    if res.is_err() && reserved {
        svc.release_bucket_reservation(&entry);
    }
    match res {
        Ok(()) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "name": name })),
        )
            .into_response(),
        Err(ObjectError::BucketAlreadyExists(_)) => {
            json_error(StatusCode::CONFLICT, "bucket already exists")
        }
        Err(ObjectError::InvalidBucketName(_)) => json_error(
            StatusCode::BAD_REQUEST,
            "invalid bucket name (3–63 chars: lowercase letters, digits, hyphens)",
        ),
        Err(e) => console_internal("object api", e),
    }
}

pub(super) async fn console_delete_bucket(
    State(svc): State<Arc<ObjectStoreService>>,
    Path((id, bucket)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let (_gate, entry) = match svc.console_auth(&headers, &id).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    match entry.store.delete_bucket(&bucket).await {
        Ok(()) => {
            svc.invalidate_usage_sample(&entry); // a freed bucket: re-walk next request
            StatusCode::NO_CONTENT.into_response()
        }
        Err(ObjectError::BucketNotEmpty(_)) => json_error(StatusCode::CONFLICT, "bucket not empty"),
        Err(ObjectError::NoSuchBucket(_)) => json_error(StatusCode::NOT_FOUND, "bucket not found"),
        Err(ObjectError::InvalidBucketName(_)) => {
            json_error(StatusCode::BAD_REQUEST, "invalid bucket name")
        }
        Err(e) => console_internal("object api", e),
    }
}

pub(super) async fn console_list_objects(
    State(svc): State<Arc<ObjectStoreService>>,
    Path((id, bucket)): Path<(String, String)>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (_gate, entry) = match svc.console_auth(&headers, &id).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    let prefix = q.get("prefix").map(String::as_str).unwrap_or("");
    // Default to folder-style "/" folding; an explicit empty delimiter means "flat".
    let delim = q.get("delimiter").map(String::as_str).unwrap_or("/");
    let delimiter = if delim.is_empty() { None } else { Some(delim) };
    let token = q.get("token").map(String::as_str).filter(|s| !s.is_empty());
    let max_keys = q
        .get("max_keys")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100);
    match entry
        .store
        .list_v2(&bucket, prefix, delimiter, token, max_keys)
        .await
    {
        Ok(page) => Json(serde_json::json!({
            "prefixes": page.common_prefixes,
            "objects": page.objects.iter().map(|m| serde_json::json!({
                "key": m.key,
                "size": m.size,
                "etag": m.etag,
                "content_type": m.content_type,
                "last_modified": m.last_modified,
                "storage_class": m.storage_class.as_s3(),
            })).collect::<Vec<_>>(),
            "is_truncated": page.is_truncated,
            "next_token": page.next_continuation_token,
        }))
        .into_response(),
        Err(ObjectError::NoSuchBucket(_)) => json_error(StatusCode::NOT_FOUND, "bucket not found"),
        Err(ObjectError::InvalidBucketName(_)) => {
            json_error(StatusCode::BAD_REQUEST, "invalid bucket name")
        }
        Err(e) => console_internal("object api", e),
    }
}

pub(super) async fn console_get_object(
    State(svc): State<Arc<ObjectStoreService>>,
    Path((id, bucket)): Path<(String, String)>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (_gate, entry) = match svc.console_auth(&headers, &id).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    let key = match q.get("key").map(String::as_str).filter(|s| !s.is_empty()) {
        Some(k) => k,
        None => return json_error(StatusCode::BAD_REQUEST, "missing key"),
    };
    let download = matches!(
        q.get("download").map(String::as_str),
        Some("1") | Some("true")
    );
    match entry.store.get_object(&bucket, key).await {
        Ok((meta, object)) => {
            // A slow object's read counts against the month's cap like any other (the console
            // is an owner's signed-in session, never public).
            if !meta.storage_class.is_standard() {
                let quota = svc.control.get_quota(&id).unwrap_or(DEFAULT_QUOTA);
                if let Err(r) = svc.charge_slow_read(&id, &quota, meta.size) {
                    return r.json();
                }
            }
            let disp = if download {
                format!("attachment; filename=\"{}\"", sanitize_filename(key))
            } else {
                "inline".to_string()
            };
            let parts: [(header::HeaderName, String); 4] = [
                (header::CONTENT_TYPE, meta.content_type.clone()),
                (header::CONTENT_LENGTH, meta.size.to_string()),
                (header::ETAG, format!("\"{}\"", meta.etag)),
                (header::CONTENT_DISPOSITION, disp),
            ];
            // First chunk read before the status line: a lost slow copy is a 500, not an
            // empty 200.
            match object.open(0, meta.size).await {
                Ok(s) => (parts, Body::from_stream(s)).into_response(),
                Err(e) => console_internal("object read", e),
            }
        }
        Err(ObjectError::NoSuchKey(_)) | Err(ObjectError::NoSuchBucket(_)) => {
            json_error(StatusCode::NOT_FOUND, "not found")
        }
        Err(ObjectError::InvalidKey(_)) | Err(ObjectError::InvalidBucketName(_)) => {
            json_error(StatusCode::BAD_REQUEST, "invalid request")
        }
        Err(e) => console_internal("object api", e),
    }
}

/// This API has no conditional writes, and one ignored would replace what its client meant to keep.
fn refuse_conditional(headers: &HeaderMap) -> Option<Response> {
    let name = conditional_header(headers)?;
    let why = format!("the header {name} is not supported here");
    Some(json_error(StatusCode::NOT_IMPLEMENTED, &why))
}

pub(super) async fn console_put_object(
    State(svc): State<Arc<ObjectStoreService>>,
    Path((id, bucket)): Path<(String, String)>,
    req: Request,
) -> Response {
    let (gate, entry) = match svc.console_auth(req.headers(), &id).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    if let Some(refusal) = refuse_conditional(req.headers()) {
        return refusal;
    }
    let key = match parse_query(req.uri().query().unwrap_or(""))
        .into_iter()
        .find(|(k, _)| k == "key")
        .map(|(_, v)| v)
        .filter(|s| !s.is_empty())
    {
        Some(k) => k,
        None => return json_error(StatusCode::BAD_REQUEST, "missing key"),
    };
    // A declared length is required to gate the byte quota AND cap the streamed body.
    let len = match write_len(&req) {
        Some(l) => l,
        None => {
            return json_error(
                StatusCode::LENGTH_REQUIRED,
                "upload requires a Content-Length",
            );
        }
    };
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let quota = svc.control.get_quota(&id).unwrap_or(DEFAULT_QUOTA);
    // The slow tier first, as on the SigV4 path: the class, then the owner's budget.
    let class = match svc.effective_class(&id, &bucket, &key, req.headers()) {
        Ok(Some(c)) => c,
        Ok(None) => return json_error(StatusCode::BAD_REQUEST, "invalid storage class"),
        Err(r) => return r.json(),
    };
    let _slow_hold = if class.is_standard() {
        None
    } else {
        let tenant = match svc.control.get_project(&id) {
            Ok(Some(p)) => p.tenant_id,
            _ => return json_error(StatusCode::NOT_FOUND, "project not found"),
        };
        match svc.reserve_slow(&id, tenant.as_deref(), len, &quota).await {
            Ok(h) => Some(h),
            Err(r) => return r.json(),
        }
    };
    // Reserve only the NET delta vs any object already at this key (a re-upload adds
    // no new object and only its size delta), mirroring the SigV4 write path.
    let existing = entry.store.object_size(&bucket, &key).await.ok().flatten();
    let adds_object = existing.is_none();
    let net_bytes = len.saturating_sub(existing.unwrap_or(0));
    if let Some(resp) = svc
        .refresh_and_reserve(&entry, &id, net_bytes, adds_object, &quota)
        .await
    {
        return reservation_json_error(resp);
    }
    // Cap the body at the declared length, INCLUDING 0: a client must not declare a
    // small (or zero) Content-Length — reserving little or nothing against the byte
    // quota — and then stream unbounded onto the shared disk. Exceeding the cap
    // aborts the write; a genuine 0-byte object (empty body) still succeeds.
    let req = limit_body(req, len);
    let reader = StreamReader::new(
        req.into_body()
            .into_data_stream()
            .map_err(std::io::Error::other),
    );
    // A delete draining the project aborts the upload as a client disconnect would.
    let opts = PutOptions {
        content_type,
        cache_control: None,
        expected_sha256: None,
        declared_len: Some(len),
        storage_class: class,
        create_only: false,
    };
    let put = entry.store.put_object_with(&bucket, &key, reader, opts);
    let put = tokio::select! {
        r = put => r,
        () = gate.draining() => {
            svc.release_reservation(&entry, net_bytes, adds_object);
            return json_error(StatusCode::SERVICE_UNAVAILABLE, "the project is being deleted");
        }
    };
    match put {
        Ok(meta) => (
            StatusCode::OK,
            Json(serde_json::json!({ "key": meta.key, "size": meta.size, "etag": meta.etag })),
        )
            .into_response(),
        Err(e) => {
            svc.release_reservation(&entry, net_bytes, adds_object);
            match e {
                ObjectError::NoSuchBucket(_) => {
                    json_error(StatusCode::NOT_FOUND, "bucket not found")
                }
                ObjectError::InvalidKey(_) => {
                    json_error(StatusCode::BAD_REQUEST, "invalid key (1 to 1024 bytes)")
                }
                ObjectError::Timeout(_) => {
                    json_error(StatusCode::REQUEST_TIMEOUT, "upload timed out")
                }
                _ => console_internal("put_object", e),
            }
        }
    }
}

pub(super) async fn console_delete_object(
    State(svc): State<Arc<ObjectStoreService>>,
    Path((id, bucket)): Path<(String, String)>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (_gate, entry) = match svc.console_auth(&headers, &id).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    if let Some(refusal) = refuse_conditional(&headers) {
        return refusal;
    }
    let key = match q.get("key").map(String::as_str).filter(|s| !s.is_empty()) {
        Some(k) => k,
        None => return json_error(StatusCode::BAD_REQUEST, "missing key"),
    };
    match entry.store.delete_object(&bucket, key).await {
        Ok(()) => {
            svc.invalidate_usage_sample(&entry); // freed space/object: re-walk next request
            StatusCode::NO_CONTENT.into_response()
        }
        Err(ObjectError::NoSuchBucket(_)) => json_error(StatusCode::NOT_FOUND, "bucket not found"),
        Err(ObjectError::InvalidKey(_)) => {
            json_error(StatusCode::BAD_REQUEST, "invalid key (1 to 1024 bytes)")
        }
        Err(e) => console_internal("object api", e),
    }
}

#[cfg(test)]
#[path = "console_sign_in_tests.rs"]
mod sign_in_tests;
