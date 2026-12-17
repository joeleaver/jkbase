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
