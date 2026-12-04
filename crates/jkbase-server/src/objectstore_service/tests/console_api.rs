//! The Bearer console object API: round trip, pagination, isolation, body caps.

use super::*;

#[tokio::test]
async fn console_browser_round_trip_pagination_and_isolation() {
    let dir = tmp("console");
    let store = store_at(&dir);
    mk_project(&store, "proj-a", "tenant-a");
    mk_project(&store, "proj-b", "tenant-b");
    let tok_a = mk_tenant_token(&store, "tenant-a");
    let tok_b = mk_tenant_token(&store, "tenant-b");
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    let go = |req: Request| {
        let app = app.clone();
        async move { status_body(app.oneshot(req).await.unwrap()).await }
    };

    // No token -> 401.
    let (st, _) = status_body(
        app.clone()
            .oneshot(
                HttpRequest::get("/_console/projects/proj-a/buckets")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Bad bucket name -> 400 (and quota slot is released, not leaked).
    let (st, _) = go(bearer(
        "POST",
        "/_console/projects/proj-a/buckets",
        &tok_a,
        "application/json",
        "{\"name\":\"AB\"}",
    ))
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Create bucket "docs".
    let (st, _) = go(bearer(
        "POST",
        "/_console/projects/proj-a/buckets",
        &tok_a,
        "application/json",
        "{\"name\":\"docs\"}",
    ))
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // Upload three objects: two under folder "a/", one at the root.
    for (key, body) in [
        ("a/1.txt", "hello"),
        ("a/2.txt", "world"),
        ("readme.txt", "top"),
    ] {
        let (st, _) = go(bearer(
            "PUT",
            &format!("/_console/projects/proj-a/buckets/docs/object?key={key}"),
            &tok_a,
            "text/plain",
            body,
        ))
        .await;
        assert_eq!(st, StatusCode::OK, "upload {key}");
    }

    // List root with delimiter "/" -> folder "a/" folded, "readme.txt" listed.
    let (st, body) = go(bearer(
        "GET",
        "/_console/projects/proj-a/buckets/docs/objects",
        &tok_a,
        "",
        "",
    ))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("\"a/\""), "prefixes should hold a/: {body}");
    assert!(
        body.contains("readme.txt"),
        "objects should hold readme.txt: {body}"
    );
    assert!(
        !body.contains("a/1.txt"),
        "nested keys must be folded, not listed: {body}"
    );

    // Descend into "a/" -> its two members, no sub-folders.
    let (st, body) = go(bearer(
        "GET",
        "/_console/projects/proj-a/buckets/docs/objects?prefix=a/",
        &tok_a,
        "",
        "",
    ))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body.contains("a/1.txt") && body.contains("a/2.txt"),
        "{body}"
    );

    // Pagination: max_keys=1 over "a/" pages cleanly via next_token.
    let (st, body) = go(bearer(
        "GET",
        "/_console/projects/proj-a/buckets/docs/objects?prefix=a/&max_keys=1",
        &tok_a,
        "",
        "",
    ))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("\"is_truncated\":true"), "{body}");
    assert!(body.contains("\"next_token\":\"a/1.txt\""), "{body}");

    // Download an object (content round-trips; Content-Disposition is attachment).
    let resp = app
        .clone()
        .oneshot(bearer(
            "GET",
            "/_console/projects/proj-a/buckets/docs/object?key=a/1.txt&download=1",
            &tok_a,
            "",
            "",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cd = resp
        .headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(
        cd.starts_with("attachment") && cd.contains("1.txt"),
        "cd: {cd}"
    );
    let (_, dl) = status_body(resp).await;
    assert_eq!(dl, "hello");

    // Cross-tenant: tenant-b's valid token must NOT reach proj-a (404, not 403).
    let (st, _) = go(bearer(
        "GET",
        "/_console/projects/proj-a/buckets",
        &tok_b,
        "",
        "",
    ))
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "cross-tenant access must 404");

    // Delete is gated + bucket-non-empty is refused, then cleanup succeeds.
    let (st, _) = go(bearer(
        "DELETE",
        "/_console/projects/proj-a/buckets/docs",
        &tok_a,
        "",
        "",
    ))
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "non-empty bucket delete must 409");

    for key in ["a/1.txt", "a/2.txt", "readme.txt"] {
        let (st, _) = go(bearer(
            "DELETE",
            &format!("/_console/projects/proj-a/buckets/docs/object?key={key}"),
            &tok_a,
            "",
            "",
        ))
        .await;
        assert_eq!(st, StatusCode::NO_CONTENT, "delete {key}");
    }
    let (st, _) = go(bearer(
        "DELETE",
        "/_console/projects/proj-a/buckets/docs",
        &tok_a,
        "",
        "",
    ))
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "empty bucket deletes");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn console_zero_length_declared_then_streamed_is_capped() {
    // A console upload that declares Content-Length: 0 (reserving nothing) but
    // streams bytes must be aborted by the 0-byte body cap — not written
    // unbounded onto the shared disk. A genuine 0-byte object still succeeds.
    let dir = tmp("console-cl0");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let tok = mk_tenant_token(&store, "tenant-x");
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    assert_eq!(
        status_body(
            app.clone()
                .oneshot(bearer(
                    "POST",
                    "/_console/projects/proj/buckets",
                    &tok,
                    "application/json",
                    "{\"name\":\"bkt\"}"
                ))
                .await
                .unwrap()
        )
        .await
        .0,
        StatusCode::CREATED
    );
    // Declare 0 but stream 100 bytes -> aborted (non-2xx), object not stored as 100B.
    let req = HttpRequest::builder()
        .method("PUT")
        .uri("/_console/projects/proj/buckets/bkt/object?key=k")
        .header("authorization", format!("Bearer {tok}"))
        .header("content-length", "0")
        .body(Body::from("x".repeat(100)))
        .unwrap();
    let st = app.clone().oneshot(req).await.unwrap().status();
    assert_ne!(st, StatusCode::OK, "CL:0 + streamed body must not succeed");
    let (gst, gbody) = status_body(
        app.clone()
            .oneshot(bearer(
                "GET",
                "/_console/projects/proj/buckets/bkt/object?key=k",
                &tok,
                "",
                "",
            ))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        gst != StatusCode::OK || gbody.is_empty(),
        "must not store beyond the 0-byte reservation"
    );

    // A genuine empty (0-byte) object still uploads fine.
    let ok = HttpRequest::builder()
        .method("PUT")
        .uri("/_console/projects/proj/buckets/bkt/object?key=empty")
        .header("authorization", format!("Bearer {tok}"))
        .header("content-length", "0")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(ok).await.unwrap().status(),
        StatusCode::OK,
        "empty object should upload"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn console_put_without_content_length_is_rejected() {
    // The byte-quota gate needs a declared length; a console upload without one
    // must 411 (can't dodge the cap), mirroring the SigV4 path.
    let dir = tmp("console-nolen");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let tok = mk_tenant_token(&store, "tenant-x");
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    // Pre-create the bucket so we reach the length check, not a 404.
    assert_eq!(
        status_body(
            app.clone()
                .oneshot(bearer(
                    "POST",
                    "/_console/projects/proj/buckets",
                    &tok,
                    "application/json",
                    "{\"name\":\"bkt\"}"
                ))
                .await
                .unwrap()
        )
        .await
        .0,
        StatusCode::CREATED
    );
    let req = HttpRequest::builder()
        .method("PUT")
        .uri("/_console/projects/proj/buckets/bkt/object?key=k")
        .header("authorization", format!("Bearer {tok}"))
        .body(Body::from("data"))
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::LENGTH_REQUIRED
    );
    let _ = std::fs::remove_dir_all(&dir);
}
