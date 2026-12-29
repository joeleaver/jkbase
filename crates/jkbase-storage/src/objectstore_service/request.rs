//! Request classification and wire helpers: body caps, write/multipart detection,
//! path canonicalisation, header/query parsing and percent-decoding.

use axum::extract::Request;
use jkbase_objectstore::{aws_chunked::max_framed_len, is_framed, sigv4::ChunkSigner};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// Replace the request body with one hard-capped at `max` bytes. Reading past `max`
/// yields an error, which the engine surfaces as a failed (aborted) write — making
/// the quota reservation authoritative regardless of the (unsigned) declared length.
pub(super) fn limit_body(req: Request, max: u64) -> Request {
    let (parts, body) = req.into_parts();
    let limited = http_body_util::Limited::new(body, max as usize);
    Request::from_parts(parts, axum::body::Body::new(limited))
}

/// A byte-adding object write = PUT on an object path (`/{bucket}/{key}`): a plain
/// object put or a multipart UploadPart. Bucket creates (`PUT /{bucket}`) add no
/// object bytes; GET/HEAD/DELETE/POST are not gated here (parts are gated at upload,
/// and CompleteMultipart only concatenates already-counted parts).
pub(super) fn is_object_write(method: &str, path: &str) -> bool {
    method == "PUT" && path_has_key(path)
}

/// True when the path has a non-empty key segment after the bucket.
pub(super) fn path_has_key(path: &str) -> bool {
    let mut it = path.trim_start_matches('/').splitn(2, '/');
    let _bucket = it.next();
    it.next().is_some_and(|k| !k.is_empty())
}

/// Split a decoded object path `/{bucket}/{key}` into its parts (key may contain
/// `/`). `None` for the bucket-list root or a bucket-only path.
pub(super) fn object_key(path: &str) -> Option<(&str, &str)> {
    let (bucket, key) = path.trim_start_matches('/').split_once('/')?;
    if bucket.is_empty() || key.is_empty() {
        return None;
    }
    Some((bucket, key))
}

/// A valid project id = the slug the control plane mints (`[a-z0-9-]`, 1..=63). Used
/// both as the store-root path component (must never be empty → the shared parent)
/// and to skip junk dirs in the multipart sweeper.
pub fn is_valid_project_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 63
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A bucket create = `PUT /{bucket}` with no key segment.
pub(super) fn is_bucket_create(method: &str, path: &str) -> bool {
    method == "PUT"
        && !path_has_key(path)
        && path
            .trim_start_matches('/')
            .split('/')
            .next()
            .is_some_and(|b| !b.is_empty())
}

/// InitiateMultipartUpload = `POST …?uploads`.
pub(super) fn is_create_multipart(method: &str, query: &[(String, String)]) -> bool {
    method == "POST" && query.iter().any(|(k, _)| k == "uploads")
}

/// CompleteMultipartUpload = `POST …?uploadId=..` (without `?uploads`).
pub(super) fn is_complete_multipart(method: &str, query: &[(String, String)]) -> bool {
    method == "POST"
        && query.iter().any(|(k, _)| k == "uploadId")
        && !query.iter().any(|(k, _)| k == "uploads")
}

/// Query parameters that choose what a request does or which upload it acts on. Named twice,
/// this front (which reads the first) and the engine (which reads the last) could act on
/// different uploads, so such a request is refused outright (the engine refuses it too).
const DISPATCH_PARAMS: [&str; 3] = ["uploads", "uploadId", "partNumber"];

/// The first of [`DISPATCH_PARAMS`] that `query` names more than once.
pub(super) fn repeated_dispatch_param(query: &[(String, String)]) -> Option<&'static str> {
    DISPATCH_PARAMS
        .into_iter()
        .find(|name| query.iter().filter(|(k, _)| k == name).count() > 1)
}

/// UploadPart = a PUT carrying `?uploadId=..&partNumber=..` (bytes, but not a new
/// object — the object materializes at CompleteMultipartUpload).
pub(super) fn is_upload_part(query: &[(String, String)]) -> bool {
    query.iter().any(|(k, _)| k == "uploadId") && query.iter().any(|(k, _)| k == "partNumber")
}

/// RFC-3986 path encoding matching the SigV4 canonical form (`uri_encode(path,
/// encode_slash=false)`): unreserved chars verbatim, `/` preserved, everything else
/// percent-encoded. Re-encoding the verified (pct-decoded) path with this yields a
/// URI axum decodes back to exactly that path — so routing matches what was signed.
fn uri_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b'/' => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Rewrite the request's path to the canonical re-encoding of `decoded_path`
/// (preserving the raw query), so the engine routes the SAME bucket/key the SigV4
/// signature was verified over. A no-op for already-canonical requests.
pub(super) fn set_canonical_path(req: Request, decoded_path: &str) -> Request {
    let (mut parts, body) = req.into_parts();
    let canon = uri_encode_path(decoded_path);
    let pq = match parts.uri.query() {
        Some(q) => format!("{canon}?{q}"),
        None => canon,
    };
    if let Ok(uri) = pq.parse::<axum::http::Uri>() {
        parts.uri = uri;
    }
    Request::from_parts(parts, body)
}

/// Declared body length for a write: `Content-Length`, or the AWS streaming header
/// `x-amz-decoded-content-length`. `None` => unknown (caller rejects with 411), so a
/// client can't dodge the quota gate by omitting the length. Of a framed body only the latter
/// counts: it is what gets stored, and the engine holds the body to it exactly.
pub(super) fn write_len(req: &Request) -> Option<u64> {
    let decoded = || len_header(req, "x-amz-decoded-content-length");
    if is_framed(req.headers()) {
        return decoded();
    }
    len_header(req, "content-length").or_else(decoded)
}

/// The most bytes the body of a write of `len` bytes may have on the wire.
pub(super) fn wire_cap(req: &Request, len: u64) -> u64 {
    if !is_framed(req.headers()) {
        return len;
    }
    let sent = len_header(req, "content-length").unwrap_or(u64::MAX);
    max_framed_len(len).min(sent)
}

fn len_header(req: &Request, name: &str) -> Option<u64> {
    let value = req.headers().get(name)?;
    value.to_str().ok()?.parse().ok()
}

/// Let the engine check signed chunks: their signatures start from the request's, and only this
/// front has the key. For a request whose `authorization` header was verified with `secret`.
pub(super) fn seed_chunk_signer(req: &mut Request, authorization: &str, secret: &str) {
    if !is_framed(req.headers()) {
        return;
    }
    // The same (last) `x-amz-date` the request was verified with.
    let headers = lower_headers(req);
    let date = headers.get("x-amz-date").map_or("", String::as_str);
    if let Some(signer) = ChunkSigner::seeded_by(authorization, date, secret) {
        req.extensions_mut().insert(signer);
    }
}

pub(super) fn lower_headers(req: &Request) -> HashMap<String, String> {
    req.headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|s| (k.as_str().to_lowercase(), s.to_string()))
        })
        .collect()
}

pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse a query string into decoded (key, value) pairs (matches the engine's own
/// canonicalisation input so SigV4 verifies identically).
pub(super) fn parse_query(qs: &str) -> Vec<(String, String)> {
    if qs.is_empty() {
        return Vec::new();
    }
    qs.split('&')
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (pct_decode(k), pct_decode(v)),
            None => (pct_decode(kv), String::new()),
        })
        .collect()
}

pub(super) fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        // Decode `%XX` from the RAW BYTES — never slice the &str by byte index, or a
        // `%` sitting just before a multibyte UTF-8 char would panic on a non-char
        // boundary (an unauthenticated request hits this before SigV4).
        if b[i] == b'%' && i + 2 < b.len() {
            match (hex_nibble(b[i + 1]), hex_nibble(b[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push((hi << 4) | lo);
                    i += 3;
                }
                _ => {
                    out.push(b'%');
                    i += 1;
                }
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pct_decode_is_byte_safe() {
        // Regression: `pct_decode("%a€")` slices "%a€"[1..3] in the old code, cutting
        // mid-`€` (a non-char boundary) → panic. The byte-safe decoder must NOT panic
        // and must treat a `%` before a multibyte char literally. Valid escapes still
        // decode; incomplete escapes pass through.
        assert_eq!(pct_decode("/a%2Fb"), "/a/b");
        assert_eq!(pct_decode("%E2%82%AC"), "€");
        assert_eq!(pct_decode("%a€"), "%a€"); // % then non-hex multibyte → literal, no panic
        assert_eq!(pct_decode("%\u{20ac}x"), "%\u{20ac}x");
        assert_eq!(pct_decode("%zz"), "%zz");
        assert_eq!(pct_decode("trailing%"), "trailing%");
        assert_eq!(pct_decode("trailing%4"), "trailing%4");
    }

    #[test]
    fn canonical_path_keeps_slashes_and_encodes_the_rest() {
        // Route-on-same-form: re-encode the verified path so the engine routes exactly
        // what SigV4 signed. No-op for normal keys; percent-encodes the rest.
        assert_eq!(uri_encode_path("/bkt/a/b/c.txt"), "/bkt/a/b/c.txt");
        assert_eq!(uri_encode_path("/bkt/hello world"), "/bkt/hello%20world");
        assert_eq!(uri_encode_path("/bkt/a+b%"), "/bkt/a%2Bb%25");
    }
}
