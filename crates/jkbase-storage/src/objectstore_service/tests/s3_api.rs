//! The SigV4 S3 path: round trips, tenant isolation, key re-binding, body caps.

use super::*;

#[tokio::test]
async fn range_and_conditional_get_over_sigv4() {
    let dir = tmp("range");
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

    app.clone()
        .oneshot(signed("PUT", "/bkt", &akid, &secret, ""))
        .await
        .unwrap();
    // PUT with Cache-Control (not a signed header — added after signing).
    let mut put = signed("PUT", "/bkt/obj", &akid, &secret, "0123456789");
    put.headers_mut().insert(
        "cache-control",
        HeaderValue::from_static("public, max-age=60"),
    );
    assert_eq!(app.clone().oneshot(put).await.unwrap().status(), StatusCode::OK);

    // Ranged SigV4 GET -> 206 + Content-Range, and Cache-Control echoed.
    let mut get = signed("GET", "/bkt/obj", &akid, &secret, "");
    get.headers_mut()
        .insert("range", HeaderValue::from_static("bytes=2-5"));
    let r = app.clone().oneshot(get).await.unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(hdr(&r, "content-range").as_deref(), Some("bytes 2-5/10"));
    assert_eq!(hdr(&r, "accept-ranges").as_deref(), Some("bytes"));
    // The proxy counts it for the key's project; not an upload, nor a stranger's refusal.
    let whose = |r: &Response| hdr(r, jkbase_proxy::storage::DOWNLOAD_PROJECT_HEADER);
    assert_eq!(whose(&r).as_deref(), Some("proj"));
    for (method, path, secret, status, owner) in [
        ("PUT", "/bkt/other", secret.as_str(), StatusCode::OK, None),
        (
            "GET",
            "/bkt/none",
            secret.as_str(),
            StatusCode::NOT_FOUND,
            Some("proj"),
        ),
        ("GET", "/bkt/obj", "wrong", StatusCode::FORBIDDEN, None),
    ] {
        let r = (app
            .clone()
            .oneshot(signed(method, path, &akid, secret, "x"))
            .await)
            .unwrap();
        assert_eq!(
            (r.status(), whose(&r).as_deref()),
            (status, owner),
            "{method} {path}"
        );
    }
    assert_eq!(
        hdr(&r, "cache-control").as_deref(),
        Some("public, max-age=60")
    );
    let (st, body) = status_body(r).await;
    assert_eq!(st, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, "2345");

    // Conditional SigV4 GET: If-None-Match with the etag -> 304.
    let head = app
        .clone()
        .oneshot(signed("HEAD", "/bkt/obj", &akid, &secret, ""))
        .await
        .unwrap();
    let etag = hdr(&head, "etag").unwrap();
    let mut cond = signed("GET", "/bkt/obj", &akid, &secret, "");
    cond.headers_mut()
        .insert("if-none-match", HeaderValue::from_str(&etag).unwrap());
    assert_eq!(
        app.clone().oneshot(cond).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );
}

#[tokio::test]
async fn signed_put_get_round_trip_and_tenant_isolation() {
    let dir = tmp("rt");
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

    // Anonymous -> 403.
    let r = app
        .clone()
        .oneshot(HttpRequest::get("/bkt/k").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    // tenant-a: create bucket + put + get.
    assert_eq!(
        app.clone()
            .oneshot(signed("PUT", "/bkt", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.clone()
            .oneshot(signed(
                "PUT",
                "/bkt/hello.txt",
                &a.access_key_id,
                &a.secret_key,
                "hi there"
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let (st, body) = status_body(
        app.clone()
            .oneshot(signed(
                "GET",
                "/bkt/hello.txt",
                &a.access_key_id,
                &a.secret_key,
                "",
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "hi there");

    // tenant-b signs validly but has its OWN store root -> /bkt doesn't exist for it.
    let r = app
        .clone()
        .oneshot(signed(
            "GET",
            "/bkt/hello.txt",
            &b.access_key_id,
            &b.secret_key,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND); // NoSuchBucket in b's namespace

    // Wrong secret -> 403.
    let r = app
        .clone()
        .oneshot(signed(
            "GET",
            "/bkt/hello.txt",
            &a.access_key_id,
            "WRONG",
            "",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn orphaned_key_rejected_after_owner_change() {
    // A key minted by tenant A, then the project is torn down WITHOUT purging the
    // key (crash) and recreated by tenant B (same slug). A's orphaned key must NOT
    // authenticate against B's store — the owner re-check fails closed.
    let dir = tmp("rebind");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-a");
    let k = store.create_access_key("proj", "tenant-a", "").unwrap();
    // Simulate same-slug recreate by a different tenant (key left orphaned).
    store.delete_project("proj").unwrap();
    mk_project(&store, "proj", "tenant-b");
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    let r = app
        .clone()
        .oneshot(signed("GET", "/bkt/x", &k.access_key_id, &k.secret_key, ""))
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::FORBIDDEN,
        "orphaned key must not work after owner change"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn empty_project_id_key_cannot_reach_the_shared_root() {
    // Regression for the empty-slug BLOCKER: a key whose project_id is "" must NOT
    // resolve its store root to the shared `objectstore/` parent (which would list
    // every other project as a "bucket"). project_entry must fail closed.
    let dir = tmp("emptyproj");
    let store = store_at(&dir);
    let data = dir.join("data");
    // A real victim project with a bucket sitting under the shared objectstore root.
    std::fs::create_dir_all(
        data.join("objectstore")
            .join("victim-proj")
            .join("secret-bkt"),
    )
    .unwrap();
    let bad = store.create_access_key("", "attacker", "evil").unwrap(); // empty project id
    let svc = Arc::new(ObjectStoreService::new(
        data,
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();

    // GET / would, without the guard, list the shared root (every project id).
    let (st, body) = status_body(
        app.clone()
            .oneshot(signed("GET", "/", &bad.access_key_id, &bad.secret_key, ""))
            .await
            .unwrap(),
    )
    .await;
    assert_ne!(st, StatusCode::OK, "empty-project key must not succeed");
    assert!(
        !body.contains("victim-proj"),
        "must not leak other projects' ids"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn body_exceeding_declared_length_is_capped_and_rejected() {
    // A client declares a tiny Content-Length (reserves tiny) but streams more —
    // the body must be capped at the reservation so it can't fill the shared disk.
    let dir = tmp("cap");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    assert_eq!(
        app.clone()
            .oneshot(signed("PUT", "/bkt", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // Declare length 2 but send 100 bytes.
    let (auth, amzd) = sigv4::sign_header(
        "PUT",
        "storage.test",
        "/bkt/k",
        &[],
        "UNSIGNED-PAYLOAD",
        &a.access_key_id,
        &a.secret_key,
        "us-east-1",
        now_secs(),
    );
    let req = HttpRequest::builder()
        .method("PUT")
        .uri("/bkt/k")
        .header("host", "storage.test")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .header("content-length", "2")
        .body(Body::from("x".repeat(100)))
        .unwrap();
    let st = app.clone().oneshot(req).await.unwrap().status();
    assert_ne!(st, StatusCode::OK, "over-length write must not succeed");
    // And the object must not be readable as the full 100 bytes.
    let (gst, gbody) = status_body(
        app.clone()
            .oneshot(signed("GET", "/bkt/k", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        gst != StatusCode::OK || gbody.len() <= 2,
        "must not store beyond the reservation"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn signed_zero_length_declared_then_streamed_is_capped() {
    // SigV4 path: declaring Content-Length: 0 (reserving nothing) then streaming
    // bytes must be capped by the 0-byte body limit, not written to the disk.
    let dir = tmp("cl0");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    assert_eq!(
        app.clone()
            .oneshot(signed("PUT", "/bkt", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let (auth, amzd) = sigv4::sign_header(
        "PUT",
        "storage.test",
        "/bkt/k",
        &[],
        "UNSIGNED-PAYLOAD",
        &a.access_key_id,
        &a.secret_key,
        "us-east-1",
        now_secs(),
    );
    let req = HttpRequest::builder()
        .method("PUT")
        .uri("/bkt/k")
        .header("host", "storage.test")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .header("content-length", "0")
        .body(Body::from("x".repeat(100)))
        .unwrap();
    let st = app.clone().oneshot(req).await.unwrap().status();
    assert_ne!(st, StatusCode::OK, "CL:0 + streamed body must not succeed");
    let (gst, gbody) = status_body(
        app.clone()
            .oneshot(signed("GET", "/bkt/k", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        gst != StatusCode::OK || gbody.is_empty(),
        "must not store beyond the 0-byte reservation"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn write_without_content_length_is_rejected() {
    let dir = tmp("nolen");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    // Sign a PUT but strip content-length -> 411 (can't dodge the quota gate).
    let (auth, amzd) = sigv4::sign_header(
        "PUT",
        "storage.test",
        "/bkt/k",
        &[],
        "UNSIGNED-PAYLOAD",
        &a.access_key_id,
        &a.secret_key,
        "us-east-1",
        now_secs(),
    );
    let req = HttpRequest::builder()
        .method("PUT")
        .uri("/bkt/k")
        .header("host", "storage.test")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .body(Body::from("data"))
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::LENGTH_REQUIRED
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn write_with_decoded_content_length_is_accepted() {
    // The SDK's streaming uploads (put_object_stream / upload_part_stream) go out
    // chunked with NO Content-Length but DO set x-amz-decoded-content-length. Prove the
    // front's write_len() picks that up so the write passes the 411 gate and stores —
    // the production-front proof for the streaming fix (the bare-engine e2e can't show
    // this, as it has no 411 gate).
    let dir = tmp("declen");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();

    // Create the bucket (signed; this one carries Content-Length naturally).
    assert_eq!(
        app.clone()
            .oneshot(signed("PUT", "/bkt", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // A write with NO Content-Length, length declared only via x-amz-decoded-content-length.
    let body = "streamed-bytes"; // 14 bytes
    let (auth, amzd) = sigv4::sign_header(
        "PUT",
        "storage.test",
        "/bkt/s.bin",
        &[],
        "UNSIGNED-PAYLOAD",
        &a.access_key_id,
        &a.secret_key,
        "us-east-1",
        now_secs(),
    );
    let req = HttpRequest::builder()
        .method("PUT")
        .uri("/bkt/s.bin")
        .header("host", "storage.test")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .header("x-amz-decoded-content-length", body.len().to_string())
        .body(Body::from(body))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );

    // It reads back intact.
    let (st, got) = status_body(
        app.clone()
            .oneshot(signed(
                "GET",
                "/bkt/s.bin",
                &a.access_key_id,
                &a.secret_key,
                "",
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got, body);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn signed_host_port_variant_is_accepted() {
    // A client signing `storage.test:443` (port included) must still verify against
    // the bare configured host `storage.test`.
    let dir = tmp("hostport");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    let (auth, amzd) = sigv4::sign_header(
        "PUT",
        "storage.test:443",
        "/bkt",
        &[],
        "UNSIGNED-PAYLOAD",
        &a.access_key_id,
        &a.secret_key,
        "us-east-1",
        now_secs(),
    );
    let req = HttpRequest::builder()
        .method("PUT")
        .uri("/bkt")
        .header("host", "storage.test:443")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .header("content-length", "0")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}
