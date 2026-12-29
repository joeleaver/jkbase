//! Conditional writes: `If-None-Match: *` ("only if the name is free"), a copy's conditions on its
//! source (which `copy` checks), and a refusal for every other form. A condition that is ignored
//! is a write the client asked not to make.

use super::*;
use axum::http::HeaderName;

pub(super) const COPY_SOURCE: &str = "x-amz-copy-source";
pub(super) const COPY_RANGE: &str = "x-amz-copy-source-range";
pub(super) const COPY_IF_MATCH: &str = "x-amz-copy-source-if-match";
pub(super) const COPY_IF_NONE_MATCH: &str = "x-amz-copy-source-if-none-match";
pub(super) const COPY_IF_MODIFIED: &str = "x-amz-copy-source-if-modified-since";
pub(super) const COPY_IF_UNMODIFIED: &str = "x-amz-copy-source-if-unmodified-since";
pub(super) const DIRECTIVE: &str = "x-amz-metadata-directive";

/// What no write supports, wherever it stands, with everything named `x-amz-copy-source*` but
/// what a copy has ([`on_copy`]): such a PUT has no body, and taken for a plain one would store
/// an empty object and call it a copy.
const UNSUPPORTED: [&str; 6] = [
    "if-match",
    "if-modified-since",
    "if-unmodified-since",
    "x-amz-if-match-last-modified-time",
    "x-amz-if-match-size",
    "x-amz-source-expected-bucket-owner",
];

fn is_unsupported(name: &str) -> bool {
    UNSUPPORTED.contains(&name) || name.starts_with(COPY_SOURCE)
}

/// What a copy supports, of what [`is_unsupported`] names.
fn on_copy(name: &str, part: bool) -> bool {
    match name {
        COPY_SOURCE | COPY_IF_MATCH | COPY_IF_NONE_MATCH | COPY_IF_MODIFIED
        | COPY_IF_UNMODIFIED => true,
        COPY_RANGE => part,
        _ => false,
    }
}

/// Whether the request is a CopyObject or UploadPartCopy. `has_key` as for
/// [`unsupported_write_header`].
pub fn is_copy(method: &Method, has_key: bool, headers: &HeaderMap) -> bool {
    *method == Method::PUT && has_key && headers.contains_key(COPY_SOURCE)
}

/// Whether a copy must have signed this header, by its lowercase name. It says what is read:
/// added to a signed upload link by whoever was given it, it would turn the leave to write one
/// object into the leave to read any.
pub fn signed_only_header(name: &str) -> bool {
    name.starts_with(COPY_SOURCE) || name == DIRECTIVE
}

/// The first header of `headers` that makes a write conditional (or a copy), whatever it says:
/// for an API that supports none.
pub fn conditional_header(headers: &HeaderMap) -> Option<&HeaderName> {
    headers
        .keys()
        .find(|name| *name == header::IF_NONE_MATCH || is_unsupported(name.as_str()))
}

/// The header a request must be refused for (501, as S3 answers one it doesn't implement), if any.
/// It may stand in the query too: that is where SDKs put `x-amz-*` headers in a presigned URL, and
/// S3 heeds them there. Nothing about a copy is supported in the query.
/// Reads are left alone. `has_key`: the path names an object, not just a bucket.
///
/// `If-None-Match` is supported as S3 has it: exactly one `*`, on what makes an object, a plain
/// PUT or CompleteMultipartUpload.
pub fn unsupported_write_header(
    method: &Method,
    has_key: bool,
    query: &[(String, String)],
    headers: &HeaderMap,
) -> Option<String> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return None;
    }
    let in_query = query.iter().map(|(k, _)| k.to_ascii_lowercase());
    let mut in_query = in_query
        .filter(|k| k == header::IF_NONE_MATCH.as_str() || k == DIRECTIVE || is_unsupported(k));
    if let Some(name) = in_query.next() {
        return Some(name);
    }
    let has = |name: &str| query.iter().any(|(k, _)| k == name);
    // As the handlers dispatch.
    let part = has("uploadId") && has("partNumber");
    let copy = is_copy(method, has_key, headers);
    let refused = |name: &str| is_unsupported(name) && !(copy && on_copy(name, part));
    let makes_object = has_key
        && match *method {
            Method::PUT => !part,
            Method::POST => has("uploadId") && !has("uploads"),
            _ => false,
        };
    let mut values = headers.get_all(header::IF_NONE_MATCH).iter();
    let star = values.next().is_some_and(|v| v == "*") && values.next().is_none();
    let may_star = makes_object && star;
    let name = headers
        .keys()
        .find(|name| refused(name.as_str()) || (!may_star && **name == header::IF_NONE_MATCH));
    name.map(|name| name.to_string())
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
        return s3_error(ObjectError::NotImplemented(name));
    }
    next.run(req).await
}
