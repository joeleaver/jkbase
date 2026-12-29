use super::*;

#[tokio::test]
async fn put_get_delete_object_over_http() {
    let (s, dir) = store();
    let app = router(s);

    // An upload with an empty key is no bucket's creation; S3's own body is.
    let large = "x".repeat(100_000);
    for (uri, body, want) in [
        ("/new-bucket/", "a file", StatusCode::BAD_REQUEST),
        ("/new-bucket/", large.as_str(), StatusCode::BAD_REQUEST),
        (
            "/new-bucket",
            "<CreateBucketConfigurationX/>",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/new-bucket/",
            "<?xml version=\"1.0\"?>\n<CreateBucketConfiguration xmlns=\"x\"><LocationConstraint>eu\
             </LocationConstraint></CreateBucketConfiguration>",
            StatusCode::OK,
        ),
    ] {
        let put = Request::put(uri).body(Body::from(body.to_string()));
        let r = app.clone().oneshot(put.unwrap()).await.unwrap();
        assert_eq!(r.status(), want, "{uri}");
    }

    // Create bucket.
    let r = app
        .clone()
        .oneshot(Request::put("/my-bucket").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // PUT object.
    let r = app
        .clone()
        .oneshot(
            Request::put("/my-bucket/dir/obj.txt")
                .header("content-type", "text/plain")
                .body(Body::from("hello http"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let etag = r
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(etag, format!("\"{:x}\"", Md5::digest(b"hello http")));

    // GET it back.
    let r = app
        .clone()
        .oneshot(
            Request::get("/my-bucket/dir/obj.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, headers, text) = body_str(r).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get("content-type").unwrap(), "text/plain");
    assert_eq!(text, "hello http");

    // GET missing -> 404 + S3 XML.
    let r = app
        .clone()
        .oneshot(Request::get("/my-bucket/nope").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, _, text) = body_str(r).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(text.contains("<Code>NoSuchKey</Code>"));

    // DELETE -> 204.
    let r = app
        .clone()
        .oneshot(
            Request::delete("/my-bucket/dir/obj.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_range_cases() {
    let m = |o: RangeOutcome| match o {
        RangeOutcome::Full => "full".to_string(),
        RangeOutcome::Unsatisfiable => "416".to_string(),
        RangeOutcome::Partial { start, end } => format!("{start}-{end}"),
    };
    let r = |s: &str, total: u64| m(parse_range(Some(&HeaderValue::from_str(s).unwrap()), total));
    assert_eq!(r("bytes=0-1023", 10000), "0-1023");
    assert_eq!(r("bytes=1024-", 10000), "1024-9999");
    assert_eq!(r("bytes=-500", 10000), "9500-9999");
    assert_eq!(r("bytes=0-0", 10000), "0-0");
    assert_eq!(r("bytes=9999-100000", 10000), "9999-9999"); // end clamped to EOF
    assert_eq!(r("bytes=-100000", 10000), "0-9999"); // suffix larger than object
    assert_eq!(r("bytes=10000-", 10000), "416"); // start == size
    assert_eq!(r("bytes=10-5", 10000), "416"); // start > end
    assert_eq!(r("bytes=-0", 10000), "416"); // last 0 bytes
    assert_eq!(r("bytes=0-1023", 0), "416"); // empty object
    assert_eq!(r("bytes=0-1,2-3", 10000), "full"); // multi-range → whole object
    assert_eq!(r("items=0-1", 10000), "full"); // unknown unit → ignore
    assert_eq!(r("bytes=abc", 10000), "full"); // malformed → ignore
    assert_eq!(m(parse_range(None, 10000)), "full");
}

#[test]
fn if_none_match_and_http_date_helpers() {
    assert!(if_none_match("*", "abc"));
    assert!(if_none_match("\"abc\"", "abc"));
    assert!(if_none_match("W/\"abc\"", "abc"));
    assert!(if_none_match("\"x\", \"abc\"", "abc"));
    assert!(!if_none_match("\"other\"", "abc"));
    assert_eq!(
        parse_http_date(&http_date(1_000_000_000)),
        Some(1_000_000_000)
    );
    assert_eq!(parse_http_date("garbage"), None);
}

#[tokio::test]
async fn range_conditional_and_cache_control_over_http() {
    let (s, dir) = store();
    let app = router(s);
    app.clone()
        .oneshot(Request::put("/rng").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = "0123456789";
    let put = app
        .clone()
        .oneshot(
            Request::put("/rng/obj")
                .header("content-type", "text/plain")
                .header("cache-control", "public, max-age=3600")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::OK);
    let etag = put
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // Full GET: 200 + Accept-Ranges + Cache-Control echoed.
    let (st, h, text) = body_str(
        app.clone()
            .oneshot(Request::get("/rng/obj").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h.get("accept-ranges").unwrap(), "bytes");
    assert_eq!(h.get("cache-control").unwrap(), "public, max-age=3600");
    assert_eq!(text, body);

    // Ranged GET: 206 + Content-Range + partial body.
    let (st, h, text) = body_str(
        app.clone()
            .oneshot(
                Request::get("/rng/obj")
                    .header("range", "bytes=2-5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::PARTIAL_CONTENT);
    assert_eq!(h.get("content-range").unwrap(), "bytes 2-5/10");
    assert_eq!(h.get("content-length").unwrap(), "4");
    assert_eq!(text, "2345");

    // Suffix range.
    let (st, _, text) = body_str(
        app.clone()
            .oneshot(
                Request::get("/rng/obj")
                    .header("range", "bytes=-3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::PARTIAL_CONTENT);
    assert_eq!(text, "789");

    // Unsatisfiable range: 416 + Content-Range bytes */10.
    let (st, h, _) = body_str(
        app.clone()
            .oneshot(
                Request::get("/rng/obj")
                    .header("range", "bytes=100-200")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(h.get("content-range").unwrap(), "bytes */10");

    // Conditional: If-None-Match with the etag → 304, no body/length, keeps validator.
    let (st, h, text) = body_str(
        app.clone()
            .oneshot(
                Request::get("/rng/obj")
                    .header("if-none-match", &etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_MODIFIED);
    assert!(text.is_empty());
    assert_eq!(h.get("etag").unwrap().to_str().unwrap(), etag);
    // A 304 must not advertise the object's full length (an empty-body CL:0 that
    // the framework adds is fine — it's the no-body length, not the resource size).
    assert_ne!(
        h.get("content-length").map(|v| v.to_str().unwrap()),
        Some("10")
    );

    // HEAD: 200 + Accept-Ranges + full Content-Length, no body.
    let (st, h, text) = body_str(
        app.clone()
            .oneshot(Request::head("/rng/obj").body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h.get("accept-ranges").unwrap(), "bytes");
    assert_eq!(h.get("content-length").unwrap(), "10");
    assert!(text.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sha256_header_binding_over_http() {
    use sha2::{Digest as Sha2Digest, Sha256};
    let (s, dir) = store();
    let app = router(s);
    app.clone()
        .oneshot(Request::put("/sha-bucket").body(Body::empty()).unwrap())
        .await
        .unwrap();

    let body = b"payload bytes";
    let good_hash = format!("{:x}", Sha256::digest(body));
    // Correct hash -> 200.
    let r = app
        .clone()
        .oneshot(
            Request::put("/sha-bucket/obj")
                .header("x-amz-content-sha256", &good_hash)
                .body(Body::from(body.as_slice()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // Wrong hash (a valid 64-char hex, but wrong value) -> 400.
    let bad_hash = "a".repeat(64);
    let r = app
        .clone()
        .oneshot(
            Request::put("/sha-bucket/obj")
                .header("x-amz-content-sha256", &bad_hash)
                .body(Body::from(body.as_slice()))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, _, xml) = body_str(r).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(xml.contains("XAmzContentSHA256Mismatch"));

    // UNSIGNED-PAYLOAD sentinel -> no check, always 200.
    let r = app
        .clone()
        .oneshot(
            Request::put("/sha-bucket/obj")
                .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
                .body(Body::from(body.as_slice()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Keys up to S3's 1024 bytes work end to end over HTTP (they used to fail around
/// 116 bytes with an I/O error); one byte more is S3's own `KeyTooLongError`.
#[tokio::test]
async fn long_keys_over_http_and_key_too_long() {
    let (s, dir) = store();
    let app = router(s);
    let r = app
        .clone()
        .oneshot(Request::put("/my-bucket").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let key = format!("bundle-inputs/{}/file.tar.gz", "a".repeat(1024 - 26));
    assert_eq!(key.len(), 1024);
    let r = app
        .clone()
        .oneshot(
            Request::put(format!("/my-bucket/{key}"))
                .body(Body::from("long key body"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let r = app
        .clone()
        .oneshot(
            Request::get(format!("/my-bucket/{key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        &to_bytes(r.into_body(), usize::MAX).await.unwrap()[..],
        b"long key body"
    );
    let r = app
        .clone()
        .oneshot(
            Request::get("/my-bucket?list-type=2&prefix=bundle-inputs/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let xml =
        String::from_utf8(to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
    assert!(xml.contains(&format!("<Key>{key}</Key>")), "{xml}");

    let r = app
        .clone()
        .oneshot(
            Request::put(format!("/my-bucket/{key}x"))
                .body(Body::from("nope"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let xml =
        String::from_utf8(to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
    assert!(xml.contains("<Code>KeyTooLongError</Code>"), "{xml}");
    let _ = std::fs::remove_dir_all(dir);
}
