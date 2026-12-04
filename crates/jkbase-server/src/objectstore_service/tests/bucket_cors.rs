//! Per-bucket CORS: config CRUD, preflights, actual-response stamping, isolation.

use super::*;

#[tokio::test]
async fn cors_crud_preflight_and_actual_stamping() {
    let dir = tmp("cors");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let k = store.create_access_key("proj", "tenant-x", "t").unwrap();
    let (akid, secret) = (k.access_key_id.clone(), k.secret_key.clone());
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();

    // Bucket + an object to fetch.
    assert_eq!(
        app.clone()
            .oneshot(signed("PUT", "/bkt", &akid, &secret, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.clone()
            .oneshot(signed("PUT", "/bkt/asset.bin", &akid, &secret, "hello"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // PutBucketCors on a bucket that doesn't exist -> 404 (not a bucket-create).
    assert_eq!(
        app.clone()
            .oneshot(signed_q("PUT", "/nope", &[("cors", "")], &akid, &secret, CORS_XML))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // PutBucketCors -> GetBucketCors round-trips.
    assert_eq!(
        app.clone()
            .oneshot(signed_q("PUT", "/bkt", &[("cors", "")], &akid, &secret, CORS_XML))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let (st, body) = status_body(
        app.clone()
            .oneshot(signed_q("GET", "/bkt", &[("cors", "")], &akid, &secret, ""))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("https://app.example.com"), "got: {body}");

    // Preflight from an ALLOWED origin (anonymous OPTIONS to the presigned URL) -> 204 + ACAO.
    let presigned = sigv4::presign(
        "GET",
        "storage.test",
        "/bkt/asset.bin",
        &akid,
        &secret,
        "us-east-1",
        3600,
        now_secs(),
    );
    let preflight = |origin: &str| {
        HttpRequest::builder()
            .method("OPTIONS")
            .uri(presigned.clone())
            .header("host", "storage.test")
            .header("origin", origin)
            .header("access-control-request-method", "GET")
            .body(Body::empty())
            .unwrap()
    };
    let ok = app
        .clone()
        .oneshot(preflight("https://app.example.com"))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        hdr(&ok, "access-control-allow-origin").as_deref(),
        Some("https://app.example.com")
    );
    assert!(hdr(&ok, "access-control-allow-methods").is_some());

    // Preflight from a DISALLOWED origin -> denied, no ACAO (browser blocks it).
    let bad = app
        .clone()
        .oneshot(preflight("https://evil.example"))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::FORBIDDEN);
    assert!(hdr(&bad, "access-control-allow-origin").is_none());

    // Actual (SigV4) GET carrying an allowed Origin -> ACAO + exposed headers.
    let mut req = signed("GET", "/bkt/asset.bin", &akid, &secret, "");
    req.headers_mut()
        .insert("origin", HeaderValue::from_static("https://app.example.com"));
    let got = app.clone().oneshot(req).await.unwrap();
    assert_eq!(got.status(), StatusCode::OK);
    assert_eq!(
        hdr(&got, "access-control-allow-origin").as_deref(),
        Some("https://app.example.com")
    );
    let expose = hdr(&got, "access-control-expose-headers").unwrap_or_default();
    assert!(expose.contains("ETag"), "expose was: {expose}");
    assert_eq!(hdr(&got, "vary").as_deref(), Some("Origin"));

    // DeleteBucketCors -> subsequent GET is 404, and preflight now denies.
    assert_eq!(
        app.clone()
            .oneshot(signed_q("DELETE", "/bkt", &[("cors", "")], &akid, &secret, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.clone()
            .oneshot(signed_q("GET", "/bkt", &[("cors", "")], &akid, &secret, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.clone()
            .oneshot(preflight("https://app.example.com"))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn cors_config_is_tenant_isolated() {
    // tenant-b hitting the same bucket NAME via ?cors resolves to ITS OWN project
    // store, never tenant-a's config.
    let dir = tmp("cors-iso");
    let store = store_at(&dir);
    mk_project(&store, "proj-a", "tenant-a");
    mk_project(&store, "proj-b", "tenant-b");
    let a = store.create_access_key("proj-a", "tenant-a", "t").unwrap();
    let b = store.create_access_key("proj-b", "tenant-b", "t").unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();

    // tenant-a: bucket + CORS config.
    app.clone()
        .oneshot(signed("PUT", "/shared", &a.access_key_id, &a.secret_key, ""))
        .await
        .unwrap();
    assert_eq!(
        app.clone()
            .oneshot(signed_q(
                "PUT",
                "/shared",
                &[("cors", "")],
                &a.access_key_id,
                &a.secret_key,
                CORS_XML
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // tenant-b GET ?cors on the same name -> 404 (its own store has no such config).
    assert_eq!(
        app.clone()
            .oneshot(signed_q(
                "GET",
                "/shared",
                &[("cors", "")],
                &b.access_key_id,
                &b.secret_key,
                ""
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}
