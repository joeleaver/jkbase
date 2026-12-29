//! S3-compatible HTTP surface over [`ObjectStore`]. Path-style routing
//! (`/{bucket}/{key}`), streamed object bodies (never buffered), and S3-style XML
//! for listings + errors.
//!
//! This layer is **unauthenticated** — the productized server uses `router(store)`
//! with per-project filesystem-root isolation as the sole tenant boundary.
//!
//! Split by responsibility: this module routes and serves objects (PUT/GET/HEAD/DELETE,
//! multipart initiate/complete); `conditions` refuses the conditional writes it doesn't
//! support, `params` the query parameters; `framed` takes the `aws-chunked` framing off uploads;
//! `copy` is CopyObject and UploadPartCopy; `listing` serves buckets and listings; `util` holds the
//! header, range, date and XML helpers and the S3 error mapping.

mod conditions;
mod copy;
mod framed;
mod listing;
mod params;
#[cfg(test)]
mod tests;
mod util;

use crate::sigv4::ChunkSigner;
use crate::{
    CompleteOptions, ObjectBody, ObjectError, ObjectMeta, ObjectStore, PutOptions, StorageClass,
};
use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use std::collections::HashMap;
use std::sync::Arc;

use conditions::*;
pub use conditions::{conditional_header, is_copy, signed_only_header, unsupported_write_header};
pub use copy::CopyRequest;
use framed::body_reader;
pub use framed::is_framed;
use listing::*;
use params::refuse_unsupported_params;
pub use params::unsupported_param;
use util::*;

/// Build the S3 router backed by `store`.
pub fn router(store: Arc<ObjectStore>) -> Router {
    let bucket = put(create_bucket)
        .delete(delete_bucket)
        .get(list_objects)
        .head(head_bucket);
    Router::new()
        .route("/", get(list_buckets))
        .route("/{bucket}", bucket.clone())
        // The AWS JavaScript SDK and minio's clients ask for a bucket this way.
        .route("/{bucket}/", bucket)
        .route(
            "/{bucket}/{*key}",
            put(put_dispatch)
                .post(post_dispatch)
                .get(get_object)
                .head(head_object)
                .delete(delete_dispatch),
        )
        .layer(middleware::from_fn(refuse_unsupported_writes))
        .layer(middleware::from_fn(refuse_unsupported_params))
        .layer(middleware::from_fn(refuse_repeated_dispatch_params))
        .with_state(store)
}

/// The most bytes a request may add to the slow tier: what the embedding server charged it
/// against the owner's slow budget. A request extension, so only the server can set it (never a
/// client header). Read by CompleteMultipartUpload, which refuses a slow upload whose object
/// would be larger ([`ObjectError::SlowAllowanceExceeded`]); absent = no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlowAllowance(pub u64);

/// Query parameters that choose what a request does or which upload it acts on.
const DISPATCH_PARAMS: [&str; 3] = ["uploads", "uploadId", "partNumber"];

/// Refuse a request naming one of [`DISPATCH_PARAMS`] twice. The handlers read the query as a
/// map (the last value wins) while a front may read the first, so a repeat could make the two
/// act on different uploads; S3 has no use for one.
async fn refuse_repeated_dispatch_params(req: Request, next: Next) -> Response {
    let pairs: Vec<(String, String)> = match Query::try_from_uri(req.uri()) {
        Ok(Query(p)) => p,
        Err(_) => return s3_error(ObjectError::InvalidArgument("malformed query".into())),
    };
    for name in DISPATCH_PARAMS {
        if pairs.iter().filter(|(k, _)| k == name).count() > 1 {
            return s3_error(ObjectError::InvalidArgument(format!(
                "query parameter {name} given more than once"
            )));
        }
    }
    next.run(req).await
}

// ---- objects --------------------------------------------------------------

/// PUT on the object path: a plain object put, or a multipart UploadPart when
/// `?uploadId=..&partNumber=..` is present; either from a stored object, with `x-amz-copy-source`.
/// The [`ChunkSigner`] is a request extension, so only the server that verified the request can set it.
async fn put_dispatch(
    State(store): State<Arc<ObjectStore>>,
    Path((bucket, key)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
    signer: Option<Extension<ChunkSigner>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if is_copy(&Method::PUT, true, &headers) {
        return match CopyRequest::open(&store, &bucket, &key, &q, &headers, body).await {
            Ok(copy) => copy.run().await,
            Err(refusal) => refusal,
        };
    }
    // Streamed straight to disk, never buffered.
    let reader = match body_reader(&headers, signer.map(|Extension(s)| s), body) {
        Ok(r) => r,
        Err(e) => return s3_error(e),
    };
    let sha256 = extract_content_sha256(&headers);
    let declared = declared_len(&headers);
    if let (Some(uid), Some(pn)) = (q.get("uploadId"), q.get("partNumber")) {
        let part_number: u32 = match pn.parse() {
            Ok(n) => n,
            Err(_) => return s3_error(ObjectError::InvalidArgument(format!("partNumber {pn}"))),
        };
        return match store
            .upload_part_capped(
                &bucket,
                uid,
                part_number,
                reader,
                sha256.as_deref(),
                declared,
            )
            .await
        {
            Ok(etag) => ([(header::ETAG, quoted(&etag))], StatusCode::OK).into_response(),
            Err(e) => s3_error(e),
        };
    }
    // Plain object put. (UploadPart ignores the class header, as S3 does: the upload's class was
    // set at initiate.)
    let storage_class = match storage_class_of(&headers) {
        Ok(c) => c,
        Err(e) => return s3_error(e),
    };
    let opts = PutOptions {
        content_type: content_type_of(&headers),
        cache_control: cache_control_of(&headers),
        expected_sha256: sha256,
        declared_len: declared,
        storage_class,
        create_only: create_only(&headers),
    };
    match store.put_object_with(&bucket, &key, reader, opts).await {
        Ok(meta) => ([(header::ETAG, quoted(&meta.etag))], StatusCode::OK).into_response(),
        Err(e) => s3_error(e),
    }
}

async fn get_object(
    State(store): State<Arc<ObjectStore>>,
    Path((bucket, key)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if q.contains_key("tagging") {
        return object_tagging(&store, &bucket, &key).await;
    }
    match store.get_object(&bucket, &key).await {
        Ok((meta, object)) => respond_object(meta, Some(object), &headers).await,
        Err(e) => s3_error(e),
    }
}

async fn head_object(
    State(store): State<Arc<ObjectStore>>,
    Path((bucket, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    match store.head_object(&bucket, &key).await {
        Ok(meta) => respond_object(meta, None, &headers).await,
        Err(e) => s3_error(e),
    }
}

/// GET `?tagging`: no object has tags. The AWS CLI asks before it copies a large object, and
/// doesn't copy without an answer.
async fn object_tagging(store: &ObjectStore, bucket: &str, key: &str) -> Response {
    match store.head_object(bucket, key).await {
        Ok(_) => xml_ok(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <Tagging xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><TagSet></TagSet></Tagging>"
                .into(),
        ),
        Err(e) => s3_error(e),
    }
}

/// Build a GET/HEAD response, honoring conditional GET (`If-None-Match` /
/// `If-Modified-Since` → 304) and a single `Range` (→ 206 / 416). `object` is `Some`
/// for GET (streamed body), `None` for HEAD. `Accept-Ranges: bytes` is always
/// advertised so clients know ranged reads are available.
async fn respond_object(
    meta: ObjectMeta,
    object: Option<ObjectBody>,
    headers: &HeaderMap,
) -> Response {
    // Conditional GET wins over Range: an unchanged resource is 304 regardless.
    if not_modified(&meta, headers) {
        return build_object_response(StatusCode::NOT_MODIFIED, &meta, None, None);
    }
    let total = meta.size;
    let Some(object) = object else {
        // HEAD: validators + Content-Length, no body.
        return build_object_response(StatusCode::OK, &meta, None, None);
    };
    match parse_range(headers.get(header::RANGE), total) {
        RangeOutcome::Full => match object.open(0, total).await {
            Ok(s) => {
                let body = Body::from_stream(s);
                build_object_response(StatusCode::OK, &meta, Some(body), None)
            }
            Err(e) => s3_error(ObjectError::Io(e)),
        },
        RangeOutcome::Unsatisfiable => range_not_satisfiable(total),
        RangeOutcome::Partial { start, end } => {
            let len = end - start + 1;
            let body = match object.open(start, len).await {
                Ok(s) => Body::from_stream(s),
                Err(e) => return s3_error(ObjectError::Io(e)),
            };
            build_object_response(
                StatusCode::PARTIAL_CONTENT,
                &meta,
                Some(body),
                Some((start, end, total)),
            )
        }
    }
}

/// DELETE on the object path: AbortMultipartUpload when `?uploadId=..`, else a
/// plain object delete.
async fn delete_dispatch(
    State(store): State<Arc<ObjectStore>>,
    Path((bucket, key)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(uid) = q.get("uploadId") {
        return match store.abort_multipart(&bucket, uid).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(e) => s3_error(e),
        };
    }
    match store.delete_object(&bucket, &key).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => s3_error(e),
    }
}

/// POST on the object path: InitiateMultipartUpload (`?uploads`) or
/// CompleteMultipartUpload (`?uploadId=..`, body lists the parts in order).
async fn post_dispatch(
    State(store): State<Arc<ObjectStore>>,
    Path((bucket, key)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
    allowance: Option<Extension<SlowAllowance>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if q.contains_key("uploads") {
        let content_type = content_type_of(&headers);
        let cache_control = cache_control_of(&headers);
        let storage_class = match storage_class_of(&headers) {
            Ok(c) => c,
            Err(e) => return s3_error(e),
        };
        return match store
            .create_multipart_with(
                &bucket,
                &key,
                &content_type,
                cache_control.as_deref(),
                storage_class,
            )
            .await
        {
            Ok(uid) => xml_ok(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                 <Bucket>{}</Bucket><Key>{}</Key><UploadId>{}</UploadId>\
                 </InitiateMultipartUploadResult>",
                xml_escape(&bucket),
                xml_escape(&key),
                xml_escape(&uid)
            )),
            Err(e) => s3_error(e),
        };
    }
    if let Some(uid) = q.get("uploadId") {
        let bytes = match axum::body::to_bytes(body, 1 << 20).await {
            Ok(b) => b,
            Err(_) => return s3_error(ObjectError::InvalidArgument("parts list too large".into())),
        };
        let parts = parse_part_numbers(&String::from_utf8_lossy(&bytes));
        let opts = CompleteOptions {
            slow_allowance: allowance.map(|Extension(SlowAllowance(n))| n),
            create_only: create_only(&headers),
        };
        return match store
            .complete_multipart_with(&bucket, &key, uid, &parts, opts)
            .await
        {
            Ok(meta) => {
                store.hash_later(&bucket, &key);
                xml_ok(format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                     <CompleteMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                     <Bucket>{}</Bucket><Key>{}</Key><ETag>{}</ETag>\
                     </CompleteMultipartUploadResult>",
                    xml_escape(&bucket),
                    xml_escape(&key),
                    xml_escape(&quoted(&meta.etag))
                ))
            }
            Err(e) => s3_error(e),
        };
    }
    s3_error(ObjectError::InvalidArgument(
        "missing ?uploads or ?uploadId".into(),
    ))
}
