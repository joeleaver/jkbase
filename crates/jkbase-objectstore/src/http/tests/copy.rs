//! Server-side copies: what arrives, what is refused, and that a failure stores nothing.

use super::create_only::send;
use super::*;
use std::path::{Path as FsPath, PathBuf};

const FROM: &str = "x-amz-copy-source";

async fn get(app: &Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    body_str(app.clone().oneshot(req).await.unwrap()).await
}

/// `bkt`, with `a b+c` in it: 6 MiB, so many reads long and enough for two parts.
async fn with_source() -> (Arc<ObjectStore>, Router, PathBuf, String) {
    let (s, dir) = store();
    let app = router(s.clone());
    let bytes: String = (0..6 << 20)
        .map(|i| char::from(b'a' + (i % 23) as u8))
        .collect();
    send(&app, "PUT", "/bkt", &[], "").await;
    let meta = [
        ("content-type", "text/css"),
        ("cache-control", "max-age=60"),
    ];
    let put = send(&app, "PUT", "/bkt/a%20b%2Bc", &meta, bytes.clone()).await;
    assert_eq!(put.0, StatusCode::OK);
    (s, app, dir, bytes)
}

const SOURCE: (&str, &str) = (FROM, "/bkt/a+b%2Bc");

fn segments(dir: &FsPath) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(segments(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[tokio::test]
async fn a_copy_has_the_bytes_and_the_metadata() {
    let (s, app, dir, bytes) = with_source().await;
    let was = s.head_object("bkt", "a b+c").await.unwrap();

    let (st, xml) = send(&app, "PUT", "/bkt/copy", &[SOURCE], "").await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    let etag = format!("<ETag>&quot;{}&quot;</ETag>", was.etag);
    assert!(
        xml.contains("<CopyObjectResult") && xml.contains(&etag),
        "{xml}"
    );
    let copy = s.head_object("bkt", "copy").await.unwrap();
    assert_eq!((copy.sha256, copy.size), (was.sha256.clone(), was.size));
    let (_, headers, got) = get(&app, "/bkt/copy").await;
    assert_eq!(headers["content-type"], "text/css");
    assert_eq!(headers["cache-control"], "max-age=60");
    assert!(got == bytes);
    // Its own bytes: the backup tells segments apart by their one key.
    assert_eq!(segments(&dir.join(".segments")).len(), 2);

    let replace = [
        SOURCE,
        ("x-amz-metadata-directive", "REPLACE"),
        ("content-type", "text/plain"),
    ];
    // Onto itself too, which is how clients change what an object says of itself.
    for to in ["/bkt/new", "/bkt/a%20b%2Bc"] {
        assert_eq!(send(&app, "PUT", to, &replace, "").await.0, StatusCode::OK);
        let (_, headers, got) = get(&app, to).await;
        assert_eq!(headers["content-type"], "text/plain");
        assert!(!headers.contains_key("cache-control") && got == bytes);
    }
    let (st, xml) = send(&app, "PUT", "/bkt/a%20b%2Bc", &[SOURCE], "").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(xml.contains("<Code>InvalidRequest</Code>"), "{xml}");

    // An empty object is an object.
    send(&app, "PUT", "/bkt/empty", &[], "").await;
    let put = send(&app, "PUT", "/bkt/empty2", &[(FROM, "bkt/empty")], "").await;
    assert_eq!(put.0, StatusCode::OK);
    assert_eq!(s.head_object("bkt", "empty2").await.unwrap().size, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_object_is_copied_in_parts() {
    let (_s, app, dir, bytes) = with_source().await;
    let (_, xml) = send(&app, "POST", "/bkt/big?uploads", &[], "").await;
    let uid = between(&xml, "<UploadId>", "</UploadId>");
    let part = |n: u32| format!("/bkt/big?uploadId={uid}&partNumber={n}");
    let last = format!("bytes=5242880-{}", bytes.len() - 1);
    for (n, range) in [(1, "bytes=0-5242879"), (2, last.as_str())] {
        let headers = [SOURCE, ("x-amz-copy-source-range", range)];
        let (st, xml) = send(&app, "PUT", &part(n), &headers, "").await;
        assert_eq!(st, StatusCode::OK, "{xml}");
        assert!(xml.contains("<CopyPartResult"), "{xml}");
    }
    let past = format!("bytes=0-{}", bytes.len());
    for range in [past.as_str(), "bytes=5-", "bytes=-5", "bytes=9-5", "0-5"] {
        let headers = [SOURCE, ("x-amz-copy-source-range", range)];
        let (st, _) = send(&app, "PUT", &part(3), &headers, "").await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{range}");
    }
    let list = "<Part><PartNumber>1</PartNumber></Part><Part><PartNumber>2</PartNumber></Part>";
    let complete = format!("/bkt/big?uploadId={uid}");
    let (st, xml) = send(&app, "POST", &complete, &[], list).await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    assert!(get(&app, "/bkt/big").await.2 == bytes);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_copy_not_made_is_an_error_and_stores_nothing() {
    let (s, app, dir, _) = with_source().await;
    let etag = s.head_object("bkt", "a b+c").await.unwrap().etag;
    let etag = etag.as_str();
    let (old, new) = (
        "Mon, 01 Jan 2024 00:00:00 GMT",
        "Fri, 01 Jan 2100 00:00:00 GMT",
    );
    const IF: &str = "x-amz-copy-source-if-match";
    const IF_NOT: &str = "x-amz-copy-source-if-none-match";
    const SINCE: &str = "x-amz-copy-source-if-modified-since";
    const NOT_SINCE: &str = "x-amz-copy-source-if-unmodified-since";
    type Headers<'a> = &'a [(&'a str, &'a str)];
    let refused: &[(u16, Headers)] = &[
        (412, &[SOURCE, (IF, "\"other\"")]),
        (412, &[SOURCE, (IF_NOT, etag)]),
        (412, &[SOURCE, (IF_NOT, etag), (SINCE, old)]),
        (412, &[SOURCE, (SINCE, new)]),
        (412, &[SOURCE, (NOT_SINCE, old)]),
        (400, &[SOURCE, (SINCE, "yesterday")]),
        (400, &[SOURCE, SOURCE]),
        (400, &[SOURCE, ("x-amz-metadata-directive", "MERGE")]),
        (404, &[(FROM, "/bkt/none")]),
        (404, &[(FROM, "/other/a+b%2Bc")]),
        (400, &[(FROM, "/bkt/a%2")]),
        (400, &[(FROM, "/bkt/%ff")]),
        (400, &[(FROM, "bkt")]),
        (400, &[(FROM, "")]),
        (400, &[(FROM, "/../bkt/a+b%2Bc")]),
        (501, &[(FROM, "/bkt/a+b%2Bc?versionId=1")]),
        (501, &[SOURCE, ("x-amz-copy-source-range", "bytes=0-1")]),
        (
            501,
            &[
                SOURCE,
                ("x-amz-copy-source-server-side-encryption-customer-key", "k"),
            ],
        ),
        (501, &[SOURCE, ("x-amz-tagging", "a=b")]),
    ];
    for (want, headers) in refused {
        let (st, xml) = send(&app, "PUT", "/bkt/copy", headers, "").await;
        assert_eq!(st.as_u16(), *want, "{headers:?} {xml}");
        assert!(xml.contains("<Error><Code>"), "{xml}");
    }
    let (st, _) = send(&app, "PUT", "/bkt/copy", &[SOURCE], "a body").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(s.head_object("bkt", "copy").await.is_err());
    // An ETag that matches outranks the date it comes with.
    let both = [SOURCE, (IF, etag), (NOT_SINCE, old)];
    let put = send(&app, "PUT", "/bkt/fine", &both, "").await;
    assert_eq!(put.0, StatusCode::OK);
    let star = [SOURCE, ("if-none-match", "*")];
    let put = send(&app, "PUT", "/bkt/fine", &star, "").await;
    assert_eq!(put.0, StatusCode::PRECONDITION_FAILED);

    // The source's bytes change, then are cut short, under it.
    send(&app, "DELETE", "/bkt/fine", &[], "").await;
    let found = segments(&dir.join(".segments"));
    assert_eq!(found.len(), 1, "{found:?}");
    let mut bytes = std::fs::read(&found[0]).unwrap();
    bytes[2_000_000] ^= 1;
    for len in [bytes.len(), 1_000_000] {
        std::fs::write(&found[0], &bytes[..len]).unwrap();
        let (st, _) = send(&app, "PUT", "/bkt/copy", &[SOURCE], "").await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(s.head_object("bkt", "copy").await.is_err());
    }
    // What was written of them goes in the background.
    for _ in 0..200 {
        if segments(&dir.join(".segments")).len() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(segments(&dir.join(".segments")).len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The AWS CLI copies nothing large without an answer.
#[tokio::test]
async fn an_object_has_no_tags() {
    let (_s, app, dir, _) = with_source().await;
    let (st, _, xml) = get(&app, "/bkt/a%20b%2Bc?tagging").await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml.contains("<TagSet></TagSet></Tagging>"), "{xml}");
    assert_eq!(
        get(&app, "/bkt/none?tagging").await.0,
        StatusCode::NOT_FOUND
    );
    let _ = std::fs::remove_dir_all(&dir);
}
