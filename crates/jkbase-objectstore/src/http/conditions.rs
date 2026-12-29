//! Conditional writes: `If-None-Match: *` ("only if the name is free"), and a refusal for every
//! other form. A condition that is ignored is a write the client asked not to make.

use super::*;
use axum::http::{HeaderName, Method};

/// What no write supports, wherever it stands. `x-amz-copy-source*` is here because there is no
/// CopyObject: such a PUT has no body, and would store an empty object and call it a copy.
const UNSUPPORTED: [&str; 6] = [
    "if-match",
    "if-modified-since",
    "if-unmodified-since",
    "x-amz-if-match-last-modified-time",
    "x-amz-if-match-size",
    "x-amz-copy-source",
];

fn is_unsupported(name: &HeaderName) -> bool {
    let name = name.as_str();
    UNSUPPORTED.contains(&name) || name.starts_with("x-amz-copy-source-")
}

/// The first header of `headers` that makes a write conditional (or a copy), whatever it says:
/// for an API that supports none.
pub fn conditional_header(headers: &HeaderMap) -> Option<&HeaderName> {
    headers
        .keys()
        .find(|name| *name == header::IF_NONE_MATCH || is_unsupported(name))
}

/// The header a request must be refused for (501, as S3 answers one it doesn't implement), if any.
/// Reads are left alone. `has_key`: the path names an object, not just a bucket.
///
/// `If-None-Match` is supported as S3 has it: exactly one `*`, on what makes an object, a plain
/// PUT or CompleteMultipartUpload.
pub fn unsupported_write_header<'h>(
    method: &Method,
    has_key: bool,
    query: &[(String, String)],
    headers: &'h HeaderMap,
) -> Option<&'h HeaderName> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return None;
    }
    let has = |name: &str| query.iter().any(|(k, _)| k == name);
    // As the handlers dispatch.
    let makes_object = has_key
        && match *method {
            Method::PUT => !(has("uploadId") && has("partNumber")),
            Method::POST => has("uploadId") && !has("uploads"),
            _ => false,
        };
    let mut values = headers.get_all(header::IF_NONE_MATCH).iter();
    let star = values.next().is_some_and(|v| v == "*") && values.next().is_none();
    if makes_object && star {
        headers.keys().find(|name| is_unsupported(name))
    } else {
        conditional_header(headers)
    }
}

/// Whether the write is for a free name only. Past [`refuse_unsupported_writes`], the header says
/// `*` or isn't there.
pub(super) fn create_only(headers: &HeaderMap) -> bool {
    headers.contains_key(header::IF_NONE_MATCH)
}

pub(super) async fn refuse_unsupported_writes(req: Request, next: Next) -> Response {
    // A query that doesn't parse was refused before this.
    let query: Vec<(String, String)> =
        Query::try_from_uri(req.uri()).map_or_else(|_| Vec::new(), |Query(q)| q);
    let path = req.uri().path().trim_start_matches('/');
    let has_key = path.split_once('/').is_some_and(|(_, key)| !key.is_empty());
    if let Some(name) = unsupported_write_header(req.method(), has_key, &query, req.headers()) {
        return s3_error(ObjectError::NotImplemented(name.to_string()));
    }
    next.run(req).await
}
