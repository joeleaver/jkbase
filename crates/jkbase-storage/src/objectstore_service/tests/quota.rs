//! Bucket/object-count and byte quotas: caps, prompt credits, overwrite churn.

use super::*;

#[tokio::test]
async fn bucket_count_quota_enforced() {
    let dir = tmp("bktcap");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let mut q = DEFAULT_QUOTA;
    q.max_buckets = 1;
    store.set_quota("proj", &q).unwrap();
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
            .oneshot(signed("PUT", "/aaa", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let (st, body) = status_body(
        app.clone()
            .oneshot(signed("PUT", "/bbb", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert!(body.contains("TooManyBuckets"), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn idempotent_recreate_at_cap_is_bucket_exists_not_quota() {
    // Residual #3: re-creating an EXISTING bucket while at the bucket cap must hit
    // the engine's idempotency (409 BucketAlreadyExists), not be misreported as
    // 409 TooManyBuckets by the reservation gate.
    let dir = tmp("recreate");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let mut q = DEFAULT_QUOTA;
    q.max_buckets = 1;
    store.set_quota("proj", &q).unwrap();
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
            .oneshot(signed("PUT", "/aaa", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // Re-PUT the same bucket while at the cap: engine idempotency, not the quota gate.
    let (st, body) = status_body(
        app.clone()
            .oneshot(signed("PUT", "/aaa", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert!(
        body.contains("BucketAlreadyExists"),
        "expected BucketAlreadyExists, got: {body}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn bucket_delete_credits_count_promptly() {
    // Residual #2: a successful bucket DELETE invalidates the usage sample so the
    // freed slot is credited on the NEXT request, not after the ≤TTL re-walk.
    let dir = tmp("bktcredit");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let mut q = DEFAULT_QUOTA;
    q.max_buckets = 1;
    store.set_quota("proj", &q).unwrap();
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    // At the cap with one bucket; a second create is refused.
    assert_eq!(
        app.clone()
            .oneshot(signed("PUT", "/aaa", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.clone()
            .oneshot(signed("PUT", "/bbb", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    // Delete frees the slot; the re-create must succeed IMMEDIATELY (no TTL wait).
    assert_eq!(
        app.clone()
            .oneshot(signed(
                "DELETE",
                "/aaa",
                &a.access_key_id,
                &a.secret_key,
                ""
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.clone()
            .oneshot(signed("PUT", "/bbb", &a.access_key_id, &a.secret_key, ""))
            .await
            .unwrap()
            .status(),
        StatusCode::OK,
        "freed bucket slot must be credited without waiting out the TTL"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn object_count_quota_enforced() {
    let dir = tmp("objcap");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let mut q = DEFAULT_QUOTA;
    q.max_objects = 1;
    store.set_quota("proj", &q).unwrap();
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
    assert_eq!(
        app.clone()
            .oneshot(signed(
                "PUT",
                "/bkt/o1",
                &a.access_key_id,
                &a.secret_key,
                "x"
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // A second object exceeds the count cap within the TTL window -> 507.
    let (st, body) = status_body(
        app.clone()
            .oneshot(signed(
                "PUT",
                "/bkt/o2",
                &a.access_key_id,
                &a.secret_key,
                "y",
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE);
    assert!(body.contains("TooManyObjects"), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Data disks count at their FULL size against the byte cap (their guests can fill them with no
/// host check), so objects can't spend that capacity; but a write that adds no bytes still
/// passes when the project is over its cap, so an over-cap project isn't frozen.
#[tokio::test]
async fn byte_cap_reserves_disks_at_full_size_but_lets_non_growing_writes_through() {
    let dir = tmp("diskreserve");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let put = |app: &axum::Router, path: &str, body: &'static str| {
        let req = signed("PUT", path, &a.access_key_id, &a.secret_key, body);
        let app = app.clone();
        async move { status_body(app.oneshot(req).await.unwrap()).await }
    };
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store.clone(),
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    assert_eq!(put(&app, "/bkt", "").await.0, StatusCode::OK);
    assert_eq!(put(&app, "/bkt/o1", "abc").await.0, StatusCode::OK);

    // A sparse 1 MiB DB disk (nothing allocated) and a 64 KiB cap: over, by reservation alone.
    let disks = dir.join("data").join("data-disks");
    std::fs::create_dir_all(&disks).unwrap();
    std::fs::File::create(disks.join("proj.db.img"))
        .unwrap()
        .set_len(1 << 20)
        .unwrap();
    let mut q = DEFAULT_QUOTA;
    q.storage_bytes_max = 64 * 1024;
    store.set_quota("proj", &q).unwrap();
    // A fresh service (no cached usage walk) sees the disk.
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    let (st, body) = put(&app, "/bkt/o2", "y").await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{body}");
    assert!(body.contains("QuotaExceeded"), "{body}");
    // A same-size overwrite grows nothing → allowed though over the cap.
    assert_eq!(put(&app, "/bkt/o1", "xyz").await.0, StatusCode::OK);
    // A growing overwrite is refused.
    assert_eq!(
        put(&app, "/bkt/o1", "wxyz").await.0,
        StatusCode::INSUFFICIENT_STORAGE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression (storage scale-out review HIGH): an overwrite reserves only its net
/// growth, so the bytes it replaces must leave the disk with it — retained versions
/// would let same-size overwrite churn fill the shared disk past any cap. And bytes a
/// DELETE frees are free again for the next write.
#[tokio::test]
async fn overwrite_churn_stays_within_the_byte_cap() {
    let dir = tmp("overwrite-churn");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let mut q = DEFAULT_QUOTA;
    q.storage_bytes_max = 4 << 20;
    store.set_quota("proj", &q).unwrap();
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    let body = "x".repeat(1 << 20);
    let put = |path: &str, body: &str| {
        let req = signed("PUT", path, &a.access_key_id, &a.secret_key, body);
        let app = app.clone();
        async move { status_body(app.oneshot(req).await.unwrap()).await }
    };
    assert_eq!(put("/bkt", "").await.0, StatusCode::OK);
    for i in 0..6 {
        let (st, b) = put("/bkt/o1", &body).await;
        assert_eq!(st, StatusCode::OK, "overwrite {i}: {b}");
    }
    let root = dir.join("data").join("objectstore").join("proj");
    let on_disk = jkbase_common::storage::dir_bytes(&root);
    assert!(
        on_disk < 4 << 20,
        "{on_disk} bytes on disk after 6 x 1 MiB overwrites"
    );
    let del = signed("DELETE", "/bkt/o1", &a.access_key_id, &a.secret_key, "");
    assert_eq!(
        app.clone().oneshot(del).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    // Past the quota sample TTL, so the gate re-measures the disk.
    tokio::time::sleep(QUOTA_TTL + Duration::from_millis(100)).await;
    let (st, b) = put("/bkt/o2", &body).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn object_overwrite_does_not_trip_count_cap() {
    // Regression for the merge-gate HIGH: a re-PUT of an EXISTING key adds no
    // object, so it must not false-trip max_objects even at the cap — while a
    // genuinely new key still does.
    let dir = tmp("objoverwrite");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let mut q = DEFAULT_QUOTA;
    q.max_objects = 1;
    store.set_quota("proj", &q).unwrap();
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
    // First write of the key consumes the 1-object budget.
    assert_eq!(
        app.clone()
            .oneshot(signed(
                "PUT",
                "/bkt/o1",
                &a.access_key_id,
                &a.secret_key,
                "v1"
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // Overwriting the SAME key (even with a larger body) must still succeed.
    assert_eq!(
        app.clone()
            .oneshot(signed(
                "PUT",
                "/bkt/o1",
                &a.access_key_id,
                &a.secret_key,
                "v2-longer"
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::OK,
        "re-PUT of an existing key must not trip the object-count cap"
    );
    // A genuinely new key still trips the cap.
    let (st, body) = status_body(
        app.clone()
            .oneshot(signed(
                "PUT",
                "/bkt/o2",
                &a.access_key_id,
                &a.secret_key,
                "x",
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE);
    assert!(body.contains("TooManyObjects"), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A delete that lands while a quota walk runs must not keep the older sample in force: the
/// walk's figures are adopted (so a tenant streaming deletes can't pin a stale, low base and
/// write past its cap), but left stale so the next check re-walks and credits the freed space.
#[test]
fn a_walk_overtaken_by_an_invalidation_is_adopted_but_stays_stale() {
    let stale = Instant::now().checked_sub(QUOTA_TTL * 2).unwrap();
    let mut u = Usage {
        base_bytes: 0,
        base_objects: 0,
        base_buckets: 0,
        sampled_at: stale,
        reserved_bytes: 5,
        reserved_objects: 1,
        reserved_buckets: 0,
        epoch: 7,
    };
    // The walk began at epoch 6; a delete bumped it to 7 while it ran.
    u.adopt_walk(6, 10 << 30, 3, 1);
    assert_eq!((u.base_bytes, u.base_objects, u.base_buckets), (10 << 30, 3, 1));
    assert_eq!((u.reserved_bytes, u.reserved_objects), (0, 0));
    assert!(u.sampled_at.elapsed() > QUOTA_TTL, "left stale: the next check walks again");

    // An un-overtaken walk is installed fresh.
    u.adopt_walk(7, 9 << 30, 2, 1);
    assert_eq!(u.base_bytes, 9 << 30);
    assert!(u.sampled_at.elapsed() <= QUOTA_TTL);

    // A fresher concurrent refresh is never clobbered.
    u.adopt_walk(7, 1, 1, 1);
    assert_eq!(u.base_bytes, 9 << 30);
}

/// A create-only write refused for its name charges nothing, however often it is asked for.
#[tokio::test]
async fn a_refused_create_only_write_charges_nothing() {
    let dir = tmp("createonly");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let mut q = DEFAULT_QUOTA;
    q.storage_bytes_max = 4 << 20;
    store.set_quota("proj", &q).unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.into_router();
    let put = |path: &str, body: &str, condition: Option<(&'static str, &'static str)>| {
        let mut req = signed("PUT", path, &a.access_key_id, &a.secret_key, body);
        if let Some((name, value)) = condition {
            req.headers_mut()
                .insert(name, HeaderValue::from_static(value));
        }
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap().status() }
    };
    let new = Some(("if-none-match", "*"));
    let most = "x".repeat(3 << 19);
    assert_eq!(put("/bkt", "", None).await, StatusCode::OK);
    assert_eq!(put("/bkt/k", "x", new).await, StatusCode::OK);
    for _ in 0..3 {
        let st = put("/bkt/k", &most, new).await;
        assert_eq!(st, StatusCode::PRECONDITION_FAILED);
        let st = put("/bkt/k", &most, Some(("if-match", "*"))).await;
        assert_eq!(st, StatusCode::NOT_IMPLEMENTED);
    }
    // Only fits if none of those left its reservation behind.
    assert_eq!(put("/bkt/other", &most, new).await, StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}
