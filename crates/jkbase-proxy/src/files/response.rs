//! The answers: a file's status and headers, and the refusals, which say nothing beyond their
//! status and are never kept by a cache.

use super::PublicFile;
use crate::body::{ProxyBody, full_body};
use hyper::body::Bytes;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Response, StatusCode};
use jkbase_routing::policy::{
    Conditionals, RangeOutcome, not_modified, parse_range, range_applies,
};
use std::time::{Duration, UNIX_EPOCH};

/// For a file whose owner set no `Cache-Control`: short, as an overwritten or closed file stays in
/// caches for as long.
const DEFAULT_CACHE_CONTROL: &str = "public, max-age=60";
const RETRY_AFTER_SECS: u64 = 5;

/// On every answer. A page among the files runs in an origin of its own without scripts, and is no
/// way into the platform's domain; any site may load a file, without credentials.
fn guard(h: &mut HeaderMap) {
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, "sandbox"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        (
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            "Accept-Ranges, Content-Range, ETag",
        ),
        (
            HeaderName::from_static("cross-origin-resource-policy"),
            "cross-origin",
        ),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
}

fn no_store(h: &mut HeaderMap) {
    let v = HeaderValue::from_static("private, no-store");
    h.insert(header::CACHE_CONTROL, v);
}

pub(super) fn refuse(status: StatusCode) -> Response<ProxyBody> {
    let text = format!("{}\n", status.canonical_reason().unwrap_or_default());
    let mut resp = Response::new(full_body(text));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    guard(h);
    no_store(h);
    let plain = HeaderValue::from_static("text/plain; charset=utf-8");
    h.insert(header::CONTENT_TYPE, plain);
    if status == StatusCode::METHOD_NOT_ALLOWED {
        h.insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
    }
    resp
}

/// [`refuse`], saying when to come back.
pub(super) fn refuse_for_now(status: StatusCode) -> Response<ProxyBody> {
    let mut resp = refuse(status);
    let secs = HeaderValue::from(RETRY_AFTER_SECS);
    resp.headers_mut().insert(header::RETRY_AFTER, secs);
    resp
}

/// The answer to a request for `file`: `len` of its bytes from `start` go into `resp`'s body.
pub(super) struct Answer {
    pub(super) resp: Response<ProxyBody>,
    pub(super) file: PublicFile,
    pub(super) start: u64,
    /// 0: `resp` is whole as it is.
    pub(super) len: u64,
}

pub(super) fn decide(file: PublicFile, head: bool, req: &HeaderMap) -> Answer {
    let get = |name| req.get(name).and_then(|v: &HeaderValue| v.to_str().ok());
    let conds = Conditionals {
        // Defined for GET alone.
        range: get(header::RANGE).filter(|_| !head),
        if_none_match: get(header::IF_NONE_MATCH),
        if_modified_since: get(header::IF_MODIFIED_SINCE),
        if_range: get(header::IF_RANGE),
    };
    let etag = format!("\"{}\"", file.etag);
    let mut h = HeaderMap::new();
    let set = |h: &mut HeaderMap, name, value: &str, or: Option<&'static str>| {
        // The owner wrote some of these.
        let value = HeaderValue::from_str(value).ok();
        if let Some(v) = value.or(or.map(HeaderValue::from_static)) {
            h.insert(name, v);
        }
    };
    guard(&mut h);
    let modified = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(file.last_modified));
    set(&mut h, header::ETAG, &etag, None);
    set(&mut h, header::LAST_MODIFIED, &modified, None);
    let cache = file
        .cache_control
        .as_deref()
        .filter(|v| !v.trim().is_empty());
    let cache = cache.unwrap_or(DEFAULT_CACHE_CONTROL);
    set(
        &mut h,
        header::CACHE_CONTROL,
        cache,
        Some(DEFAULT_CACHE_CONTROL),
    );

    // A date can't name a version: two may be of the same second. So a resumed download is only
    // continued by its entity tag.
    let same = conds
        .if_range
        .is_none_or(|v| v.trim_start().starts_with('"'))
        && range_applies(&conds, &etag, file.last_modified);
    let (status, start, len) = if not_modified(&conds, &etag, file.last_modified) {
        (StatusCode::NOT_MODIFIED, 0, 0)
    } else {
        let range = conds.range.filter(|_| same);
        match range.map_or(RangeOutcome::Full, |spec| parse_range(spec, file.size)) {
            RangeOutcome::Full => (StatusCode::OK, 0, file.size),
            RangeOutcome::Partial { start, end } => {
                let range = format!("bytes {start}-{end}/{}", file.size);
                set(&mut h, header::CONTENT_RANGE, &range, None);
                (StatusCode::PARTIAL_CONTENT, start, end - start + 1)
            }
            RangeOutcome::Unsatisfiable => {
                h.remove(header::ETAG);
                h.remove(header::LAST_MODIFIED);
                no_store(&mut h);
                let range = format!("bytes */{}", file.size);
                set(&mut h, header::CONTENT_RANGE, &range, None);
                (StatusCode::RANGE_NOT_SATISFIABLE, 0, 0)
            }
        }
    };
    if status != StatusCode::NOT_MODIFIED {
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        if status != StatusCode::RANGE_NOT_SATISFIABLE {
            const UNKNOWN: &str = "application/octet-stream";
            let kind = Some(file.content_type.as_str()).filter(|v| !v.trim().is_empty());
            set(
                &mut h,
                header::CONTENT_TYPE,
                kind.unwrap_or(UNKNOWN),
                Some(UNKNOWN),
            );
        }
    }
    let mut resp = Response::new(full_body(Bytes::new()));
    *resp.status_mut() = status;
    *resp.headers_mut() = h;
    Answer {
        resp,
        file,
        start,
        len: if head { 0 } else { len },
    }
}
