//! Bucket operations and listings: ListBuckets, ListObjects (V1/V2, with delimiter
//! folding) and ListMultipartUploads.

use super::*;
use std::time::Duration;

/// The most a CreateBucket body may take, and how long; a real one has a few hundred bytes.
const MAX_CONFIG: usize = 64 * 1024;
const CONFIG_WAIT: Duration = Duration::from_secs(30);

/// Any other body than S3's is refused: an upload whose key is empty asks for `/{bucket}/` too,
/// and a 200 would tell its client that the content is stored.
pub(super) async fn create_bucket(
    State(store): State<Arc<ObjectStore>>,
    Path(bucket): Path<String>,
    body: Body,
) -> Response {
    let body = tokio::time::timeout(CONFIG_WAIT, axum::body::to_bytes(body, MAX_CONFIG)).await;
    if !matches!(body, Ok(Ok(b)) if b.is_empty() || is_bucket_config(&b)) {
        return s3_error(ObjectError::NotABucketConfig);
    }
    match store.create_bucket(&bucket).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => s3_error(e),
    }
}

/// Whether `body` is a `CreateBucketConfiguration`. Its region and the rest have no effect here.
fn is_bucket_config(body: &[u8]) -> bool {
    const NAME: &str = "CreateBucketConfiguration";
    let Ok(xml) = std::str::from_utf8(body) else {
        return false;
    };
    let mut xml = xml.trim_start_matches('\u{feff}').trim();
    if xml.starts_with("<?xml") {
        xml = xml
            .split_once("?>")
            .map_or("", |(_, rest)| rest.trim_start());
    }
    let Some(rest) = xml.strip_prefix('<').and_then(|x| x.strip_prefix(NAME)) else {
        return false;
    };
    rest.starts_with(|c: char| c == '>' || c == '/' || c.is_ascii_whitespace())
        && (rest.ends_with(&format!("</{NAME}>")) || rest.find('>') == Some(rest.len() - 1))
}

pub(super) async fn delete_bucket(
    State(store): State<Arc<ObjectStore>>,
    Path(bucket): Path<String>,
) -> Response {
    match store.delete_bucket(&bucket).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => s3_error(e),
    }
}

pub(super) async fn head_bucket(
    State(store): State<Arc<ObjectStore>>,
    Path(bucket): Path<String>,
) -> StatusCode {
    match store.bucket_exists(&bucket).await {
        Ok(true) => StatusCode::OK,
        Ok(false) => StatusCode::NOT_FOUND,
        Err(_) => StatusCode::BAD_REQUEST,
    }
}

pub(super) async fn list_buckets(State(store): State<Arc<ObjectStore>>) -> Response {
    match store.list_buckets().await {
        Ok(names) => {
            let mut x = String::from(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListAllMyBucketsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Buckets>",
            );
            for n in names {
                x.push_str(&format!("<Bucket><Name>{}</Name></Bucket>", xml_escape(&n)));
            }
            x.push_str("</Buckets></ListAllMyBucketsResult>");
            xml_ok(x)
        }
        Err(e) => s3_error(e),
    }
}

/// What S3 says of a bucket in its first region, and of one that never had versions: clients ask
/// before they do anything else.
const LOCATION: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
     <LocationConstraint xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"/>";
const VERSIONING: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
     <VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"/>";

/// GET /{bucket} — ListObjects, ListMultipartUploads (`?uploads`), `?location` or `?versioning`.
/// Supports V1 (`?marker`) and V2 (`?continuation-token` / `?start-after`)
/// pagination styles and `?max-keys` (default 1000, clamped 1–1000).
pub(super) async fn list_objects(
    State(store): State<Arc<ObjectStore>>,
    Path(bucket): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    // Branch on ?uploads = ListMultipartUploads.
    if q.contains_key("uploads") {
        return list_multipart_uploads_handler(store, bucket).await;
    }
    for (name, answer) in [("location", LOCATION), ("versioning", VERSIONING)] {
        if q.contains_key(name) {
            return match store.bucket_exists(&bucket).await {
                Ok(true) => xml_ok(answer.to_string()),
                Ok(false) => s3_error(ObjectError::NoSuchBucket(bucket)),
                Err(e) => s3_error(e),
            };
        }
    }

    let prefix = q.get("prefix").map(String::as_str).unwrap_or("");
    // V2 continuation-token takes priority; fall back to V1 marker.
    let start_after = q
        .get("continuation-token")
        .or_else(|| q.get("start-after"))
        .or_else(|| q.get("marker"))
        .map(String::as_str);
    // Clamp here too so the echoed <MaxKeys> reflects the EFFECTIVE value the engine
    // used (1..=1000), not the raw client-supplied number.
    let max_keys: usize = q
        .get("max-keys")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1000)
        .clamp(1, 1000);

    // `?delimiter=` switches to V2 folding (CommonPrefixes), e.g. for the own-bucket binding's
    // `list-objects` and S3 clients that pass a delimiter.
    if let Some(delim) = q.get("delimiter").filter(|d| !d.is_empty()) {
        return match store
            .list_v2(&bucket, prefix, Some(delim), start_after, max_keys)
            .await
        {
            Ok(page) => {
                let mut x = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                     <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                     <Name>{}</Name><Prefix>{}</Prefix><Delimiter>{}</Delimiter>\
                     <MaxKeys>{max_keys}</MaxKeys><KeyCount>{}</KeyCount>\
                     <IsTruncated>{}</IsTruncated>",
                    xml_escape(&bucket),
                    xml_escape(prefix),
                    xml_escape(delim),
                    page.objects.len() + page.common_prefixes.len(),
                    page.is_truncated,
                );
                if let Some(ref tok) = page.next_continuation_token {
                    x.push_str(&format!(
                        "<NextContinuationToken>{}</NextContinuationToken>",
                        xml_escape(tok)
                    ));
                }
                for m in page.objects {
                    x.push_str(&contents_xml(&m));
                }
                for p in page.common_prefixes {
                    x.push_str(&format!(
                        "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
                        xml_escape(&p)
                    ));
                }
                x.push_str("</ListBucketResult>");
                xml_ok(x)
            }
            Err(e) => s3_error(e),
        };
    }

    match store
        .list_objects(&bucket, prefix, start_after, max_keys)
        .await
    {
        Ok(page) => {
            let key_count = page.objects.len();
            let mut x = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                 <Name>{}</Name><Prefix>{}</Prefix>\
                 <MaxKeys>{max_keys}</MaxKeys>\
                 <KeyCount>{key_count}</KeyCount>\
                 <IsTruncated>{}</IsTruncated>",
                xml_escape(&bucket),
                xml_escape(prefix),
                page.is_truncated,
            );
            // Pagination tokens — emit both V1 and V2 forms when truncated.
            if let Some(ref tok) = page.next_continuation_token {
                x.push_str(&format!(
                    "<NextContinuationToken>{}</NextContinuationToken>",
                    xml_escape(tok)
                ));
                x.push_str(&format!("<NextMarker>{}</NextMarker>", xml_escape(tok)));
            }
            // Echo the input tokens so V2 clients can round-trip.
            if let Some(ct) = q.get("continuation-token") {
                x.push_str(&format!(
                    "<ContinuationToken>{}</ContinuationToken>",
                    xml_escape(ct)
                ));
            }
            if let Some(sa) = q.get("start-after") {
                x.push_str(&format!("<StartAfter>{}</StartAfter>", xml_escape(sa)));
            }
            for m in page.objects {
                x.push_str(&contents_xml(&m));
            }
            x.push_str("</ListBucketResult>");
            xml_ok(x)
        }
        Err(e) => s3_error(e),
    }
}

/// ListMultipartUploads — returns pending uploads for the bucket.
pub(super) async fn list_multipart_uploads_handler(
    store: Arc<ObjectStore>,
    bucket: String,
) -> Response {
    match store.list_multipart_uploads(&bucket).await {
        Ok(uploads) => {
            let mut x = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <ListMultipartUploadsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                 <Bucket>{}</Bucket>",
                xml_escape(&bucket)
            );
            for u in uploads {
                x.push_str(&format!(
                    "<Upload><Key>{}</Key><UploadId>{}</UploadId><Initiated>{}</Initiated></Upload>",
                    xml_escape(&u.key),
                    xml_escape(&u.upload_id),
                    iso8601(u.initiated),
                ));
            }
            x.push_str("</ListMultipartUploadsResult>");
            xml_ok(x)
        }
        Err(e) => s3_error(e),
    }
}
