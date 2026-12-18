use super::*;

#[tokio::test]
async fn list_objects_returns_s3_xml() {
    let (s, dir) = store();
    let app = router(s);
    app.clone()
        .oneshot(Request::put("/b-ucket").body(Body::empty()).unwrap())
        .await
        .unwrap();
    for k in ["img/a", "img/b", "doc/c"] {
        app.clone()
            .oneshot(
                Request::put(format!("/b-ucket/{k}"))
                    .body(Body::from("x"))
                    .unwrap(),
            )
            .await
            .unwrap();
    }
    let r = app
        .clone()
        .oneshot(
            Request::get("/b-ucket?prefix=img/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, _, xml) = body_str(r).await;
    assert_eq!(status, StatusCode::OK);
    assert!(xml.contains("<Key>img/a</Key>"));
    assert!(xml.contains("<Key>img/b</Key>"));
    assert!(!xml.contains("doc/c"));
    assert!(xml.contains("<KeyCount>2</KeyCount>"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn list_objects_pagination_over_http() {
    let (s, dir) = store();
    let app = router(s.clone());
    app.clone()
        .oneshot(Request::put("/pg-bucket").body(Body::empty()).unwrap())
        .await
        .unwrap();
    for k in ["a", "b", "c", "d", "e"] {
        app.clone()
            .oneshot(
                Request::put(format!("/pg-bucket/{k}"))
                    .body(Body::from("x"))
                    .unwrap(),
            )
            .await
            .unwrap();
    }
    // First page of 2.
    let r = app
        .clone()
        .oneshot(
            Request::get("/pg-bucket?max-keys=2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, _, xml) = body_str(r).await;
    assert_eq!(status, StatusCode::OK);
    assert!(xml.contains("<IsTruncated>true</IsTruncated>"));
    assert!(xml.contains("<NextContinuationToken>"));
    // Extract token.
    let tok_start = xml.find("<NextContinuationToken>").unwrap() + "<NextContinuationToken>".len();
    let tok_end = xml.find("</NextContinuationToken>").unwrap();
    let token = &xml[tok_start..tok_end];
    assert_eq!(token, "b");

    // Second page using continuation-token.
    let r = app
        .clone()
        .oneshot(
            Request::get(format!("/pg-bucket?max-keys=2&continuation-token={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (_, _, xml2) = body_str(r).await;
    assert!(xml2.contains("<Key>c</Key>"));
    assert!(xml2.contains("<Key>d</Key>"));
    assert!(!xml2.contains("<Key>e</Key>")); // not on this page yet
    let _ = std::fs::remove_dir_all(&dir);
}
