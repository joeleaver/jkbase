//! CopyObject and UploadPartCopy: a PUT whose bytes are those of an object in the same store.
//!
//! Clients rename by copying and then deleting the source, so a success that isn't one loses the
//! file. **The status is sent when the copy is stored, never before.** S3 sends its 200 early on a
//! long copy, blank lines to keep the client waiting, and an error may follow in the body: a client
//! that doesn't look there deletes the only copy. Here a client that gives up waiting sees a
//! failure, its copy is dropped, and the source is still there; for objects that take longer than
//! it waits there is the multipart copy, which SDKs use for large ones.
//!
//! In two steps, so that a server can charge the copy in between: [`CopyRequest::open`] finds the
//! source and holds that version of it, [`CopyRequest::run`] copies exactly those bytes. No other
//! store can be named: a source is looked up in the one the request was let into.

use super::*;
use crate::store::{CopyTurn, copied, now_secs};
use std::time::Duration;

/// S3's limit for one copy, of an object or a part.
const MAX_COPY: u64 = 5 << 30;

/// How long the end of a copy's (empty) body may take.
const BODY_WAIT: Duration = Duration::from_secs(30);

/// A copy whose source is open and whose conditions held; nothing is read or written yet.
/// Dropped at any point, it leaves nothing.
pub struct CopyRequest {
    store: Arc<ObjectStore>,
    bucket: String,
    to: To,
    source: ObjectMeta,
    /// Pinned: this version, whatever becomes of the name.
    body: ObjectBody,
    start: u64,
    len: u64,
    _turn: CopyTurn,
}

enum To {
    Object { key: String, opts: PutOptions },
    Part { upload_id: String, number: u32 },
}

impl CopyRequest {
    /// Open the copy that a PUT of `bucket/key` with these headers asks for ([`is_copy`]), past
    /// [`unsupported_write_header`]; else S3's answer.
    pub async fn open(
        store: &Arc<ObjectStore>,
        bucket: &str,
        key: &str,
        query: &HashMap<String, String>,
        headers: &HeaderMap,
        body: Body,
    ) -> Result<Self, Response> {
        let opened = Self::find(store, bucket, key, query, headers, body);
        opened.await.map_err(s3_error)
    }

    async fn find(
        store: &Arc<ObjectStore>,
        bucket: &str,
        key: &str,
        query: &HashMap<String, String>,
        headers: &HeaderMap,
        body: Body,
    ) -> Result<Self, ObjectError> {
        let source = one(headers, COPY_SOURCE)?.unwrap_or_default();
        let (from_bucket, from_key) = parse_source(source)?;
        let conditions = Conditions::of(headers)?;
        let range = one(headers, COPY_RANGE)?
            .map(parse_copy_range)
            .transpose()?;
        let keep_meta = match one(headers, DIRECTIVE)? {
            None | Some("COPY") => true,
            Some("REPLACE") => false,
            Some(other) => {
                return Err(ObjectError::InvalidArgument(format!(
                    "unknown {DIRECTIVE} {other:?}"
                )));
            }
        };
        // The tags of a source are none, but new ones would be lost.
        let mut tags = headers.get_all("x-amz-tagging").iter();
        if tags.any(|v| !v.is_empty()) {
            return Err(ObjectError::NotImplemented("x-amz-tagging".into()));
        }
        let mut to = match (query.get("uploadId"), query.get("partNumber")) {
            (Some(upload_id), Some(n)) => {
                let number = n
                    .parse::<u32>()
                    .map_err(|_| ObjectError::InvalidArgument(format!("partNumber {n}")))?;
                store.check_part(bucket, upload_id, number).await?;
                To::Part {
                    upload_id: upload_id.clone(),
                    number,
                }
            }
            (None, None) => {
                let opts = PutOptions {
                    content_type: content_type_of(headers),
                    cache_control: cache_control_of(headers),
                    storage_class: storage_class_of(headers)?,
                    create_only: create_only(headers),
                    ..Default::default()
                };
                store.check_put(bucket, key, opts.create_only).await?;
                let key = key.to_string();
                To::Object { key, opts }
            }
            // Not an object's copy: it would replace the object with a part.
            _ => {
                return Err(ObjectError::InvalidArgument(
                    "a part needs both uploadId and partNumber".into(),
                ));
            }
        };
        // Read to its end, which is also what lets the connection notice that its client left.
        let ended = tokio::time::timeout(BODY_WAIT, axum::body::to_bytes(body, 0)).await;
        if !matches!(ended, Ok(Ok(_))) {
            return Err(ObjectError::InvalidRequest(
                "a copy takes its bytes from its source, not from a body".into(),
            ));
        }

        let turn = store.copy_turn().await?;
        let (source, body) = store.get_object(&from_bucket, &from_key).await?;
        conditions.check(&source)?;
        let (start, len) = match range {
            None => (0, source.size),
            Some((first, last)) if last < source.size => (first, last - first + 1),
            Some(_) => {
                return Err(ObjectError::InvalidArgument(format!(
                    "the range is not within the source object, of {} bytes",
                    source.size
                )));
            }
        };
        if len > MAX_COPY {
            return Err(ObjectError::InvalidRequest(format!(
                "one copy can be of {MAX_COPY} bytes at most; copy a larger object in parts"
            )));
        }
        if let To::Object { key, opts } = &mut to
            && keep_meta
        {
            let itself = from_bucket == bucket && from_key == *key;
            if itself && opts.storage_class == source.storage_class {
                return Err(ObjectError::InvalidRequest(
                    "a copy of an object to itself must change its metadata or storage class"
                        .into(),
                ));
            }
            opts.content_type = source.content_type.clone();
            opts.cache_control = source.cache_control.clone();
        }
        Ok(Self {
            store: store.clone(),
            bucket: bucket.to_string(),
            to,
            source,
            body,
            start,
            len,
            _turn: turn,
        })
    }

    /// The bytes the copy will write: exactly these, or it fails.
    pub fn size(&self) -> u64 {
        self.len
    }

    /// Of the version that is copied.
    pub fn source_class(&self) -> StorageClass {
        self.source.storage_class
    }

    /// Copy, and answer once it is stored.
    pub async fn run(self) -> Response {
        let (store, bucket, len) = (&self.store, &self.bucket, Some(self.len));
        // All of an object whose hash is known must come to it again.
        let all = self.len == self.source.size;
        let sha256 = self.source.sha256.filter(|_| all);
        let reader = copied(self.body, self.start, self.len);
        let done = match self.to {
            To::Object { key, opts } => {
                let opts = PutOptions {
                    expected_sha256: sha256,
                    declared_len: len,
                    ..opts
                };
                let put = store.put_object_with(bucket, &key, reader, opts).await;
                put.map(|m| ("CopyObjectResult", m.etag, m.last_modified))
            }
            To::Part { upload_id, number } => {
                let part = store.upload_part_capped(
                    bucket,
                    &upload_id,
                    number,
                    reader,
                    sha256.as_deref(),
                    len,
                );
                part.await.map(|etag| ("CopyPartResult", etag, now_secs()))
            }
        };
        match done {
            Ok((result, etag, modified)) => xml_ok(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <{result} xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                 <LastModified>{}</LastModified><ETag>{}</ETag></{result}>",
                iso8601(modified),
                xml_escape(&quoted(&etag))
            )),
            // Our disk's fault, not the client's.
            Err(ObjectError::ContentSha256Mismatch) => s3_error(ObjectError::Io(
                std::io::Error::other("a copy's source no longer has the SHA-256 recorded for it"),
            )),
            Err(e) => s3_error(e),
        }
    }
}

/// A header's one value. Repeated, the signature's check and this could each read another.
fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ObjectError> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    match (value.to_str(), values.next()) {
        (Ok(v), None) => Ok(Some(v)),
        _ => Err(ObjectError::InvalidArgument(format!(
            "{name} must be given once, in ASCII"
        ))),
    }
}

/// `x-amz-copy-source`: `[/]bucket/key`, percent-encoded. What can't be read for sure is refused
/// rather than guessed: the wrong object copied, the right one is deleted next.
fn parse_source(value: &str) -> Result<(String, String), ObjectError> {
    let bad = |why: &str| ObjectError::InvalidArgument(format!("{COPY_SOURCE} {why}"));
    if let Some((_, query)) = value.split_once('?') {
        // There are no versions to name.
        return Err(if query.starts_with("versionId") {
            ObjectError::NotImplemented(format!("{COPY_SOURCE} with a versionId"))
        } else {
            bad("must have a ? in a key percent-encoded")
        });
    }
    let path = decode(value).ok_or_else(|| bad("must be percent-encoded UTF-8"))?;
    match path.strip_prefix('/').unwrap_or(&path).split_once('/') {
        Some((bucket, key)) if !bucket.is_empty() && !key.is_empty() => {
            Ok((bucket.to_string(), key.to_string()))
        }
        _ => Err(bad("must be bucket/key")),
    }
}

/// Percent-decoded, a `+` being a space, as S3 reads this header (clients encode a real one).
fn decode(s: &str) -> Option<String> {
    let hex = |b: Option<u8>| (b? as char).to_digit(16);
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => (hex(bytes.next())? * 16 + hex(bytes.next())?) as u8,
            b'+' => b' ',
            b => b,
        });
    }
    String::from_utf8(out).ok()
}

/// `bytes=first-last`, both given and inclusive: S3 takes no other form here.
fn parse_copy_range(value: &str) -> Result<(u64, u64), ObjectError> {
    let number = |s: &str| {
        let digits = s.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| s.parse::<u64>().ok()).flatten()
    };
    value
        .strip_prefix("bytes=")
        .and_then(|r| r.split_once('-'))
        .and_then(|(a, b)| Some((number(a)?, number(b)?)))
        .filter(|(first, last)| first <= last)
        .ok_or_else(|| {
            ObjectError::InvalidArgument(format!("{COPY_RANGE} must be bytes=first-last"))
        })
}

/// What the source is held to.
struct Conditions<'a> {
    matches: Option<&'a str>,
    none_match: Option<&'a str>,
    modified_since: Option<u64>,
    unmodified_since: Option<u64>,
}

impl<'a> Conditions<'a> {
    fn of(headers: &'a HeaderMap) -> Result<Self, ObjectError> {
        // Not ignored, as an unreadable date is on a GET: the copy would be made regardless.
        let date = |name| match one(headers, name)? {
            None => Ok(None),
            Some(v) => parse_http_date(v)
                .map(Some)
                .ok_or_else(|| ObjectError::InvalidArgument(format!("{name} is not an HTTP date"))),
        };
        Ok(Self {
            matches: one(headers, COPY_IF_MATCH)?,
            none_match: one(headers, COPY_IF_NONE_MATCH)?,
            modified_since: date(COPY_IF_MODIFIED)?,
            unmodified_since: date(COPY_IF_UNMODIFIED)?,
        })
    }

    /// As S3 combines them: an ETag condition outranks the date it comes with.
    fn check(&self, source: &ObjectMeta) -> Result<(), ObjectError> {
        let failed = match (self.matches, self.unmodified_since) {
            (Some(m), _) => (!if_match(m, &source.etag)).then_some(COPY_IF_MATCH),
            (None, Some(t)) => (source.last_modified > t).then_some(COPY_IF_UNMODIFIED),
            (None, None) => None,
        };
        let failed = failed.or(match (self.none_match, self.modified_since) {
            (Some(m), _) => if_none_match(m, &source.etag).then_some(COPY_IF_NONE_MATCH),
            (None, Some(t)) => (source.last_modified <= t).then_some(COPY_IF_MODIFIED),
            (None, None) => None,
        });
        failed.map_or(Ok(()), |name| Err(ObjectError::PreconditionFailed(name)))
    }
}

/// `If-Match`: `*`, or a listed etag equal to ours. A weak one never is.
fn if_match(header_val: &str, etag: &str) -> bool {
    let mut listed = header_val.split(',').map(str::trim);
    listed.any(|t| t == "*" || t.trim_matches('"') == etag)
}
