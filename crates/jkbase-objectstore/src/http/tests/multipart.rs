use super::*;

#[tokio::test]
async fn multipart_over_http() {
    let (s, dir) = store();
    let app = router(s);
    app.clone()
        .oneshot(Request::put("/mp-bucket").body(Body::empty()).unwrap())
        .await
        .unwrap();

    // Initiate.
    let r = app
        .clone()
        .oneshot(
            Request::post("/mp-bucket/big.bin?uploads")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (_, _, xml) = body_str(r).await;
    let uid = between(&xml, "<UploadId>", "</UploadId>");

    // Upload two parts (all but the last must be at least 5 MiB, as in S3).
    let first = "A".repeat(5 << 20);
    for (n, data) in [(1, first.clone()), (2, "BB".to_string())] {
        let r = app
            .clone()
            .oneshot(
                Request::put(format!("/mp-bucket/big.bin?uploadId={uid}&partNumber={n}"))
                    .body(Body::from(data))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    // ListMultipartUploads.
    let r = app
        .clone()
        .oneshot(
            Request::get("/mp-bucket?uploads")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, _, xml) = body_str(r).await;
    assert_eq!(status, StatusCode::OK);
    assert!(xml.contains("<UploadId>"));
    assert!(xml.contains("<Key>big.bin</Key>"));

    // Complete (parts listed in order).
    let complete = "<CompleteMultipartUpload>\
        <Part><PartNumber>1</PartNumber></Part>\
        <Part><PartNumber>2</PartNumber></Part></CompleteMultipartUpload>";
    let r = app
        .clone()
        .oneshot(
            Request::post(format!("/mp-bucket/big.bin?uploadId={uid}"))
                .body(Body::from(complete))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, _, xml) = body_str(r).await;
    assert_eq!(status, StatusCode::OK);
    assert!(xml.contains("CompleteMultipartUploadResult"));

    // GET returns the concatenation.
    let r = app
        .clone()
        .oneshot(
            Request::get("/mp-bucket/big.bin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (_, _, text) = body_str(r).await;
    assert_eq!(text, first + "BB");
    let _ = std::fs::remove_dir_all(&dir);
}

async fn call(app: &Router, req: Request<Body>) -> (StatusCode, String) {
    let (st, _, body) = body_str(app.clone().oneshot(req).await.unwrap()).await;
    (st, body)
}

/// A repeat of `uploads`, `uploadId` or `partNumber` is refused before any handler: the
/// handlers take the last value, a front may take the first, and the two must never disagree
/// about which upload a request acts on.
#[tokio::test]
async fn a_repeated_dispatch_param_is_refused() {
    let (s, dir) = store();
    let app = router(s);
    call(&app, Request::put("/dup").body(Body::empty()).unwrap()).await;
    let r = call(
        &app,
        Request::post("/dup/k?uploads").body(Body::empty()).unwrap(),
    )
    .await;
    let uid = between(&r.1, "<UploadId>", "</UploadId>");
    for (method, uri) in [
        ("POST", format!("/dup/k?uploadId=bogus&uploadId={uid}")),
        ("POST", "/dup/k?uploads&uploads".to_string()),
        (
            "PUT",
            format!("/dup/k?uploadId={uid}&partNumber=1&partNumber=2"),
        ),
        ("DELETE", format!("/dup/k?uploadId={uid}&upload%49d=x")),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(&uri)
            .body(Body::from("x"))
            .unwrap();
        let (st, body) = call(&app, req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{method} {uri}");
        assert!(body.contains("more than once"), "{body}");
    }
    // The upload is untouched: one part, then a normal complete.
    let part = Request::put(format!("/dup/k?uploadId={uid}&partNumber=1"))
        .body(Body::from("x"))
        .unwrap();
    assert_eq!(call(&app, part).await.0, StatusCode::OK);
    let done = Request::post(format!("/dup/k?uploadId={uid}"))
        .body(Body::from(
            "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber></Part></CompleteMultipartUpload>",
        ))
        .unwrap();
    assert_eq!(call(&app, done).await.0, StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A complete carrying a [`SlowAllowance`] refuses a slow upload whose object is larger, in the
/// commit itself; a standard upload is never limited by it.
#[tokio::test]
async fn complete_refuses_a_slow_upload_past_its_allowance() {
    let (s, dir) = store();
    let app = router(s);
    call(&app, Request::put("/allow").body(Body::empty()).unwrap()).await;
    let initiate = |key: &str, class: Option<&str>| {
        let mut b = Request::post(format!("/allow/{key}?uploads"));
        if let Some(c) = class {
            b = b.header("x-amz-storage-class", c);
        }
        b.body(Body::empty()).unwrap()
    };
    let complete = |key: &str, uid: &str, allowance: Option<u64>| {
        let mut req = Request::post(format!("/allow/{key}?uploadId={uid}"))
            .body(Body::from(
                "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber></Part></CompleteMultipartUpload>",
            ))
            .unwrap();
        if let Some(n) = allowance {
            req.extensions_mut().insert(SlowAllowance(n));
        }
        req
    };
    for (key, class) in [("slow", Some("STANDARD_IA")), ("std", None)] {
        let (_, xml) = call(&app, initiate(key, class)).await;
        let uid = between(&xml, "<UploadId>", "</UploadId>");
        let part = Request::put(format!("/allow/{key}?uploadId={uid}&partNumber=1"))
            .body(Body::from("12345"))
            .unwrap();
        assert_eq!(call(&app, part).await.0, StatusCode::OK);
        if class.is_some() {
            let (st, body) = call(&app, complete(key, &uid, Some(4))).await;
            assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{body}");
            assert!(body.contains("QuotaExceeded"), "{body}");
            // Refused before anything changed: the upload is still there to complete.
            assert_eq!(
                call(&app, complete(key, &uid, Some(5))).await.0,
                StatusCode::OK
            );
        } else {
            assert_eq!(
                call(&app, complete(key, &uid, Some(0))).await.0,
                StatusCode::OK
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
