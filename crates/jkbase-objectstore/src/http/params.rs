//! Refuses query parameters nobody here acts on. S3 names sub-resources in the query (`?tagging`,
//! `?acl`, `?versionId=`), and one that is ignored turns the request into another: `PUT ?tagging`
//! would replace the object with the tags' XML, `DELETE ?tagging` delete it.

use super::*;
use axum::http::Method;

/// What a path names.
#[derive(Clone, Copy)]
enum Target {
    Service,
    Bucket,
    Object,
}

/// What S3 reads under these names and we don't have. A read may carry other names (S3 ignores
/// those too): it changes nothing, and a signed link keeps the names its maker gave it.
const UNSUPPORTED_READS: [&str; 33] = [
    "abac",
    "accelerate",
    "acl",
    "analytics",
    "attributes",
    "cors",
    "encryption",
    "intelligent-tiering",
    "inventory",
    "legal-hold",
    "lifecycle",
    "logging",
    "metadataConfiguration",
    "metadataTable",
    "metrics",
    "notification",
    "object-lock",
    "ownershipControls",
    "policy",
    "policyStatus",
    "publicAccessBlock",
    "replication",
    "requestPayment",
    "restore",
    "retention",
    "select",
    "session",
    "tagging",
    "torrent",
    "uploadId",
    "versionId",
    "versions",
    "website",
];

/// The query parameter a request must be refused for (501), if any. A write or a delete may carry
/// only names listed here for what it does; a read is refused for S3's known names we don't have.
/// `path` is decoded. A bucket's `?cors` is refused too: a front that has it takes it out first.
pub fn unsupported_param<'q>(
    method: &Method,
    path: &str,
    query: &'q [(String, String)],
) -> Option<&'q str> {
    let target = match path.trim_start_matches('/').split_once('/') {
        Some((_, key)) if !key.is_empty() => Target::Object,
        _ if path.trim_matches('/').is_empty() => Target::Service,
        _ => Target::Bucket,
    };
    let has = |name: &str| query.iter().any(|(k, _)| k == name);
    let read = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    let supported = |name: &str, value: &str| match (target, method.as_str(), name) {
        // The operation's name, which SDKs add for logs, and what a stray `&` leaves.
        (_, _, "x-id" | "") => true,
        // Signatures, and the headers SDKs move into a signed link. Those that ask for a copy or a
        // condition are refused by `unsupported_write_header`; the rest have no effect here.
        _ if name
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("x-amz-")) =>
        {
            true
        }
        // Half a pair is no part, and would be stored as the whole object.
        (Target::Object, "PUT", "uploadId") => has("partNumber"),
        (Target::Object, "PUT", "partNumber") => has("uploadId"),
        (Target::Object, "POST", "uploads") => !has("uploadId"),
        (Target::Object, "POST" | "DELETE", "uploadId") => true,
        // Download managers ask for the first part to learn how many there are, and take an answer
        // without a count as the whole object.
        (Target::Object, "GET" | "HEAD", "partNumber") => value == "1",
        // Answered with none; the AWS CLI asks before it copies a large object.
        (Target::Object, "GET", "tagging") => true,
        (Target::Object, "GET" | "HEAD", "uploads") => false,
        (Target::Bucket, "HEAD", "uploads" | "location" | "versioning") => false,
        _ => read && !UNSUPPORTED_READS.contains(&name),
    };
    let refused = query.iter().find(|(k, v)| !supported(k, v));
    refused.map(|(k, _)| k.as_str())
}

pub(super) async fn refuse_unsupported_params(req: Request, next: Next) -> Response {
    // A query that doesn't parse was refused before this.
    let query: Vec<(String, String)> =
        Query::try_from_uri(req.uri()).map_or_else(|_| Vec::new(), |Query(q)| q);
    if let Some(name) = unsupported_param(req.method(), req.uri().path(), &query) {
        return s3_error(ObjectError::NotImplemented(format!("?{name}")));
    }
    next.run(req).await
}
