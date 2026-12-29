//! Header, range, date and XML helpers, and the S3 error mapping.

use super::*;
use crate::aws_chunked::ChunkedError;

pub(super) fn quoted(etag: &str) -> String {
    format!("\"{etag}\"")
}

/// The declared body length, used only to size the upload deadline. Prefers
/// `x-amz-decoded-content-length` (the true payload size for aws-chunked, where
/// Content-Length is the larger framed size), falling back to Content-Length.
/// `None` when absent.
pub(super) fn declared_len(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("x-amz-decoded-content-length")
        .or_else(|| headers.get(header::CONTENT_LENGTH))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
}

/// Extract `x-amz-content-sha256` only when it looks like a literal hex digest
/// (64 lowercase hex chars). Sentinel values like `UNSIGNED-PAYLOAD` and
/// `STREAMING-AWS4-HMAC-SHA256-PAYLOAD` are treated as absent (`framed` checks the latter).
pub(super) fn extract_content_sha256(headers: &HeaderMap) -> Option<String> {
    let v = headers.get("x-amz-content-sha256")?.to_str().ok()?;
    // Accept upper- or lower-case hex (some header-auth SDKs send uppercase); the
    // engine lowercases before comparing. UNSIGNED-PAYLOAD / STREAMING-* fall through.
    if v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(v.to_string())
    } else {
        None
    }
}

/// Extract `<PartNumber>N</PartNumber>` values from a CompleteMultipartUpload body
/// in document order (the parts are concatenated in that order).
pub(super) fn parse_part_numbers(xml: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<PartNumber>") {
        rest = &rest[i + "<PartNumber>".len()..];
        match rest.find("</PartNumber>") {
            Some(j) => {
                if let Ok(n) = rest[..j].trim().parse::<u32>() {
                    out.push(n);
                }
                rest = &rest[j..];
            }
            None => break,
        }
    }
    out
}

pub(super) const STORAGE_CLASS: &str = "x-amz-storage-class";

/// `x-amz-storage-class` on a PUT or multipart initiate: absent is STANDARD, and a class
/// jkbase doesn't offer is refused (S3's `InvalidStorageClass`) rather than stored as
/// something it isn't.
pub(super) fn storage_class_of(headers: &HeaderMap) -> Result<StorageClass, ObjectError> {
    let Some(v) = headers.get(STORAGE_CLASS) else {
        return Ok(StorageClass::Standard);
    };
    let s = v.to_str().unwrap_or_default();
    StorageClass::from_s3(s).ok_or_else(|| ObjectError::InvalidStorageClass(s.to_string()))
}

/// One `<Contents>` entry of a listing, with S3's `<StorageClass>` on every object.
pub(super) fn contents_xml(m: &ObjectMeta) -> String {
    format!(
        "<Contents><Key>{}</Key><LastModified>{}</LastModified><ETag>{}</ETag><Size>{}</Size>\
         <StorageClass>{}</StorageClass></Contents>",
        xml_escape(&m.key),
        iso8601(m.last_modified),
        xml_escape(&quoted(&m.etag)),
        m.size,
        m.storage_class.as_s3(),
    )
}

pub(super) fn content_type_of(headers: &HeaderMap) -> String {
    header_str(headers, header::CONTENT_TYPE).unwrap_or_else(|| "application/octet-stream".into())
}

/// Client `Cache-Control` to persist + echo (bounded so one absurd value can't bloat
/// the sidecar). `None` when absent/empty.
pub(super) fn cache_control_of(headers: &HeaderMap) -> Option<String> {
    header_str(headers, header::CACHE_CONTROL).filter(|s| !s.is_empty() && s.len() <= 512)
}

pub(super) fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Assemble the object response. All representations carry the validators (ETag,
/// Last-Modified), `Cache-Control` (if set), and `Accept-Ranges: bytes`; a 206 adds
/// `Content-Range` + the partial `Content-Length`; a 200/HEAD adds the full
/// `Content-Length`; a 304 carries validators only (no body, no length).
pub(super) fn build_object_response(
    status: StatusCode,
    meta: &ObjectMeta,
    body: Option<Body>,
    content_range: Option<(u64, u64, u64)>,
) -> Response {
    let mut b = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, meta.content_type.as_str())
        .header(header::ETAG, quoted(&meta.etag))
        .header(header::LAST_MODIFIED, http_date(meta.last_modified))
        .header(header::ACCEPT_RANGES, "bytes");
    if let Some(cc) = &meta.cache_control {
        b = b.header(header::CACHE_CONTROL, cc.as_str());
    }
    // As S3: the header only for a class other than STANDARD.
    if !meta.storage_class.is_standard() {
        b = b.header(STORAGE_CLASS, meta.storage_class.as_s3());
    }
    match content_range {
        Some((start, end, total)) => {
            b = b
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{total}"),
                )
                .header(header::CONTENT_LENGTH, (end - start + 1).to_string());
        }
        // 200 (GET or HEAD) carries the full length; 304 carries none.
        None if status != StatusCode::NOT_MODIFIED => {
            b = b.header(header::CONTENT_LENGTH, meta.size.to_string());
        }
        None => {}
    }
    b.body(body.unwrap_or_else(Body::empty))
        .unwrap_or_else(|_| s3_error(ObjectError::Io(std::io::Error::other("response build"))))
}

pub(super) fn range_not_satisfiable(total: u64) -> Response {
    Response::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header(header::CONTENT_RANGE, format!("bytes */{total}"))
        .header(header::ACCEPT_RANGES, "bytes")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response())
}

pub(super) enum RangeOutcome {
    Full,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

/// Parse a single `Range: bytes=…`. Per RFC 9110 a malformed / unknown-unit / multi-
/// range spec is IGNORED (serve the full 200), while a well-formed but out-of-bounds
/// range is `Unsatisfiable` (→ 416). Byte offsets are inclusive.
pub(super) fn parse_range(h: Option<&HeaderValue>, total: u64) -> RangeOutcome {
    let Some(spec) = h.and_then(|v| v.to_str().ok()) else {
        return RangeOutcome::Full;
    };
    let Some(rest) = spec.trim().strip_prefix("bytes=") else {
        return RangeOutcome::Full;
    };
    // Single range only — a comma (multi-range) falls back to the full object (S3 does).
    if rest.contains(',') {
        return RangeOutcome::Full;
    }
    let Some((a, b)) = rest.split_once('-') else {
        return RangeOutcome::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    let (start, end) = match (a.is_empty(), b.is_empty()) {
        // "-N": the final N bytes.
        (true, false) => match b.parse::<u64>() {
            Ok(0) => return RangeOutcome::Unsatisfiable,
            Ok(_) if total == 0 => return RangeOutcome::Unsatisfiable,
            Ok(n) => (total - n.min(total), total - 1),
            Err(_) => return RangeOutcome::Full,
        },
        // "start-": from `start` to EOF.
        (false, true) => match a.parse::<u64>() {
            Ok(start) if start < total => (start, total - 1),
            Ok(_) => return RangeOutcome::Unsatisfiable,
            Err(_) => return RangeOutcome::Full,
        },
        // "start-end".
        (false, false) => match (a.parse::<u64>(), b.parse::<u64>()) {
            (Ok(start), Ok(end)) => {
                if start > end || start >= total {
                    return RangeOutcome::Unsatisfiable;
                }
                (start, end.min(total - 1))
            }
            _ => return RangeOutcome::Full,
        },
        // "-" alone: malformed.
        (true, true) => return RangeOutcome::Full,
    };
    RangeOutcome::Partial { start, end }
}

/// RFC 9110 conditional GET: `If-None-Match` (weak compare) takes precedence over
/// `If-Modified-Since`. `true` ⇒ respond 304 Not Modified.
pub(super) fn not_modified(meta: &ObjectMeta, headers: &HeaderMap) -> bool {
    if let Some(inm) = header_str(headers, header::IF_NONE_MATCH) {
        return if_none_match(&inm, &meta.etag);
    }
    if let Some(ims) = header_str(headers, header::IF_MODIFIED_SINCE)
        && let Some(since) = parse_http_date(&ims)
    {
        return meta.last_modified <= since;
    }
    false
}

/// `If-None-Match`: `*` matches any existing object; otherwise a listed etag equal to
/// ours (weak comparison — a `W/` prefix is ignored) is a match.
pub(super) fn if_none_match(header_val: &str, etag: &str) -> bool {
    let ours = etag.trim_matches('"');
    header_val.split(',').any(|t| {
        let t = t.trim();
        t == "*" || t.strip_prefix("W/").unwrap_or(t).trim_matches('"') == ours
    })
}

/// Parse an RFC 1123 HTTP-date (`Sun, 06 Nov 1994 08:49:37 GMT`) — the form we emit
/// as Last-Modified and clients echo back. Unparseable ⇒ `None` (⇒ not a 304).
pub(super) fn parse_http_date(s: &str) -> Option<u64> {
    chrono::NaiveDateTime::parse_from_str(s.trim(), "%a, %d %b %Y %H:%M:%S GMT")
        .ok()
        .map(|dt| dt.and_utc().timestamp().max(0) as u64)
}

pub(super) fn iso8601(secs: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S.000Z")
        .to_string()
}

pub(super) fn http_date(secs: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0)
        .unwrap_or_default()
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}

pub(super) fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub(super) fn xml_ok(body: String) -> Response {
    ([(header::CONTENT_TYPE, "application/xml")], body).into_response()
}

/// Map a storage error onto the matching S3 error code + HTTP status + XML body.
pub(super) fn s3_error(e: ObjectError) -> Response {
    let (status, code) = match &e {
        ObjectError::NoSuchBucket(_) => (StatusCode::NOT_FOUND, "NoSuchBucket"),
        ObjectError::NoSuchKey(_) => (StatusCode::NOT_FOUND, "NoSuchKey"),
        ObjectError::AlreadyExists(_) => (StatusCode::PRECONDITION_FAILED, "PreconditionFailed"),
        ObjectError::BucketAlreadyExists(_) => (StatusCode::CONFLICT, "BucketAlreadyExists"),
        ObjectError::BucketNotEmpty(_) => (StatusCode::CONFLICT, "BucketNotEmpty"),
        ObjectError::InvalidBucketName(_) => (StatusCode::BAD_REQUEST, "InvalidBucketName"),
        // S3's own code for a key past the 1024-byte limit, so SDKs report it as such.
        ObjectError::InvalidKey(k) if k.len() > 1024 => {
            (StatusCode::BAD_REQUEST, "KeyTooLongError")
        }
        ObjectError::InvalidKey(_) => (StatusCode::BAD_REQUEST, "InvalidArgument"),
        ObjectError::NoSuchUpload(_) => (StatusCode::NOT_FOUND, "NoSuchUpload"),
        ObjectError::InvalidArgument(_) => (StatusCode::BAD_REQUEST, "InvalidArgument"),
        ObjectError::Timeout(_) => (StatusCode::REQUEST_TIMEOUT, "RequestTimeout"),
        ObjectError::ContentSha256Mismatch => {
            (StatusCode::BAD_REQUEST, "XAmzContentSHA256Mismatch")
        }
        ObjectError::NotABucketConfig => (StatusCode::BAD_REQUEST, "MalformedXML"),
        ObjectError::InvalidPartOrder => (StatusCode::BAD_REQUEST, "InvalidPartOrder"),
        ObjectError::EntityTooSmall(_) => (StatusCode::BAD_REQUEST, "EntityTooSmall"),
        ObjectError::InvalidStorageClass(_) => (StatusCode::BAD_REQUEST, "InvalidStorageClass"),
        ObjectError::PreconditionFailed(_) => {
            (StatusCode::PRECONDITION_FAILED, "PreconditionFailed")
        }
        ObjectError::InvalidRequest(_) => (StatusCode::BAD_REQUEST, "InvalidRequest"),
        ObjectError::SlowDown(_) => (StatusCode::SERVICE_UNAVAILABLE, "SlowDown"),
        ObjectError::NotImplemented(_) => (StatusCode::NOT_IMPLEMENTED, "NotImplemented"),
        ObjectError::Chunked(e) => match e {
            ChunkedError::Malformed(_) => (StatusCode::BAD_REQUEST, "InvalidRequest"),
            ChunkedError::Truncated | ChunkedError::WrongLength { .. } => {
                (StatusCode::BAD_REQUEST, "IncompleteBody")
            }
            ChunkedError::ChecksumMismatch(_) => (StatusCode::BAD_REQUEST, "BadDigest"),
            ChunkedError::SignatureMismatch => (StatusCode::FORBIDDEN, "SignatureDoesNotMatch"),
            ChunkedError::Unsupported(_) => (StatusCode::NOT_IMPLEMENTED, "NotImplemented"),
        },
        ObjectError::SlowTierUnavailable => (StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable"),
        // As the server refuses a slow write over its owner's cap.
        ObjectError::SlowAllowanceExceeded { .. } => {
            (StatusCode::INSUFFICIENT_STORAGE, "QuotaExceeded")
        }
        ObjectError::CorruptMeta(_) | ObjectError::Io(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "InternalError")
        }
    };
    // Internal failures carry host detail (index errors, paths): log it, don't send it.
    let message = match &e {
        ObjectError::CorruptMeta(_) | ObjectError::Io(_) => {
            tracing::warn!(error = %e, "object store internal error");
            "We encountered an internal error. Please try again.".to_string()
        }
        _ => e.to_string(),
    };
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{}</Message></Error>",
        xml_escape(&message)
    );
    (status, [(header::CONTENT_TYPE, "application/xml")], body).into_response()
}
