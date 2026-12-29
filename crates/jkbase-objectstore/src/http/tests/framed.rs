//! `aws-chunked` uploads over HTTP, with bodies recorded from the AWS CLI and SDKs.

use super::*;
use crate::aws_chunked::recorded::*;

/// `PUT uri` with a framed `body`, its headers as the SDKs send them.
fn upload(uri: &str, hash: &str, trailer: Option<&str>, body: &str) -> Request<Body> {
    let mut req = Request::put(uri)
        .header("content-encoding", "aws-chunked")
        .header("x-amz-content-sha256", hash)
        .header("x-amz-decoded-content-length", DATA.len());
    if let Some(trailer) = trailer {
        req = req.header("x-amz-trailer", trailer);
    }
    req.body(Body::from(body.to_string())).unwrap()
}

fn signed(uri: &str, recorded: &Signed, body: &str) -> Request<Body> {
    let (hash, trailer) = if recorded.body == JAVA.body {
        (SIGNED, None)
    } else {
        (SIGNED_TRAILER, Some("x-amz-checksum-crc32"))
    };
    let mut req = upload(uri, hash, trailer, body);
    req.extensions_mut().insert(recorded.signer());
    req
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    body_str(app.clone().oneshot(req).await.unwrap()).await
}

async fn get(app: &Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    send(app, Request::get(uri).body(Body::empty()).unwrap()).await
}

async fn app_with_bucket() -> (Router, std::path::PathBuf) {
    let (s, dir) = store();
    let app = router(s);
    let created = send(&app, Request::put("/bkt").body(Body::empty()).unwrap()).await;
    assert_eq!(created.0, StatusCode::OK);
    (app, dir)
}

#[tokio::test]
async fn framed_uploads_store_only_their_data() {
    let (app, dir) = app_with_bucket().await;
    let etag = quoted(&format!("{:x}", Md5::digest(DATA)));
    let crc64 = Some("x-amz-checksum-crc64nvme");
    let mut also_gzip = upload("/bkt/k", UNSIGNED, crc64, CLI);
    let encodings = HeaderValue::from_static("gzip,AWS-Chunked");
    also_gzip
        .headers_mut()
        .insert("content-encoding", encodings);
    let mut unnamed = upload("/bkt/k", UNSIGNED, crc64, CLI);
    unnamed.headers_mut().remove("content-encoding");
    for (n, mut req) in [
        upload("/bkt/k", UNSIGNED, crc64, CLI),
        upload("/bkt/k", UNSIGNED, Some("x-amz-checksum-crc32"), JS_STREAM),
        signed("/bkt/k", &JAVA, JAVA.body),
        signed("/bkt/k", &JAVA_TRAILER, JAVA_TRAILER.body),
        also_gzip,
        unnamed,
    ]
    .into_iter()
    .enumerate()
    {
        let uri = format!("/bkt/k{n}");
        *req.uri_mut() = uri.parse().unwrap();
        let (st, headers, body) = send(&app, req).await;
        assert_eq!((st, body.as_str()), (StatusCode::OK, ""), "{uri}");
        assert_eq!(headers[header::ETAG], etag);
        let (st, headers, body) = get(&app, &uri).await;
        assert_eq!((st, body.as_str()), (StatusCode::OK, DATA), "{uri}");
        assert_eq!(headers[header::ETAG], etag);
        assert!(!headers.contains_key("content-encoding"));
    }

    let (_, _, xml) = send(
        &app,
        Request::post("/bkt/parts?uploads")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let uid = between(&xml, "<UploadId>", "</UploadId>");
    let part = format!("/bkt/parts?uploadId={uid}&partNumber=1");
    let sha256 = Some("x-amz-checksum-sha256");
    let (st, headers, _) = send(&app, upload(&part, UNSIGNED, sha256, BOTO3_SHA256)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(headers[header::ETAG], etag);
    // A refused part leaves the good one in its place.
    let cut = &BOTO3_SHA256[..BOTO3_SHA256.len() - 2];
    let (st, ..) = send(&app, upload(&part, UNSIGNED, sha256, cut)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let list = "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber></Part>\
                </CompleteMultipartUpload>";
    let complete = Request::post(format!("/bkt/parts?uploadId={uid}"));
    let (st, ..) = send(&app, complete.body(Body::from(list)).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(get(&app, "/bkt/parts").await.2, DATA);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn refused_framed_uploads_store_nothing() {
    let (app, dir) = app_with_bucket().await;
    let crc64 = Some("x-amz-checksum-crc64nvme");
    let cli = |body: &str| upload("/bkt/k", UNSIGNED, crc64, body);
    let with = |name: &'static str, value: &'static str| {
        let mut req = cli(CLI);
        let value = HeaderValue::from_static(value);
        req.headers_mut().insert(name, value);
        req
    };
    let without = |name: &str| {
        let mut req = cli(CLI);
        req.headers_mut().remove(name);
        req
    };
    let mut repeated = cli(CLI);
    let plain = HeaderValue::from_static("UNSIGNED-PAYLOAD");
    repeated.headers_mut().append("x-amz-content-sha256", plain);
    let mut unverified = signed("/bkt/k", &JAVA, JAVA.body);
    unverified.extensions_mut().clear();
    let changed = JAVA.body.replace(DATA, "123456780");
    // The trailer's signature covers a checksum that is right in itself.
    let resigned = JAVA_TRAILER.body.replace("22e047", "22e048");

    for (what, req, status, code) in [
        (
            "early end",
            cli(&CLI[..CLI.len() - 2]),
            400,
            "IncompleteBody",
        ),
        (
            "no last chunk",
            cli("9\r\n123456789\r\n"),
            400,
            "IncompleteBody",
        ),
        ("empty", cli(""), 400, "IncompleteBody"),
        (
            "data after the end",
            cli(&format!("{CLI}x")),
            400,
            "InvalidRequest",
        ),
        ("no framing", cli(DATA), 400, "IncompleteBody"),
        (
            "wrong checksum",
            cli(&CLI.replace(DATA, "123456780")),
            400,
            "BadDigest",
        ),
        (
            "too long",
            with("x-amz-decoded-content-length", "8"),
            400,
            "InvalidRequest",
        ),
        (
            "too short",
            with("x-amz-decoded-content-length", "10"),
            400,
            "IncompleteBody",
        ),
        (
            "no length",
            without("x-amz-decoded-content-length"),
            400,
            "InvalidRequest",
        ),
        (
            "no trailer named",
            without("x-amz-trailer"),
            400,
            "InvalidRequest",
        ),
        (
            "unknown checksum",
            with("x-amz-trailer", "x-amz-checksum-md5"),
            501,
            "NotImplemented",
        ),
        (
            "unknown form",
            with("x-amz-content-sha256", "STREAMING-X"),
            501,
            "NotImplemented",
        ),
        (
            "contradiction",
            with("x-amz-content-sha256", "UNSIGNED-PAYLOAD"),
            400,
            "InvalidRequest",
        ),
        (
            "only the encoding",
            without("x-amz-content-sha256"),
            400,
            "InvalidRequest",
        ),
        ("two hashes", repeated, 400, "InvalidRequest"),
        ("nobody to verify", unverified, 501, "NotImplemented"),
        (
            "changed data",
            signed("/bkt/k", &JAVA, &changed),
            403,
            "SignatureDoesNotMatch",
        ),
        (
            "changed trailer",
            signed("/bkt/k", &JAVA_TRAILER, &resigned),
            403,
            "SignatureDoesNotMatch",
        ),
        (
            "another request's",
            signed("/bkt/k", &JAVA_TRAILER, JAVA.body),
            403,
            "SignatureDoesNotMatch",
        ),
    ] {
        let (st, _, xml) = send(&app, req).await;
        assert_eq!(st.as_u16(), status, "{what}: {xml}");
        assert_eq!(between(&xml, "<Code>", "</Code>"), code, "{what}");
        assert_eq!(get(&app, "/bkt/k").await.0, StatusCode::NOT_FOUND, "{what}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
