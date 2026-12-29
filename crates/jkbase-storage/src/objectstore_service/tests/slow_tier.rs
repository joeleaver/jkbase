//! The slow tier at the S3 front: the write's class, the owner's budget, the read cap, the
//! short life of a signed link, and no anonymous read.

use super::*;
use jkbase_common::config::SlowSet;
use std::collections::BTreeMap;

pub(super) struct Rig {
    pub dir: PathBuf,
    pub svc: Arc<ObjectStoreService>,
    pub app: axum::Router,
    pub akid: String,
    pub secret: String,
}

/// `proj` (tenant-x) with the given slow budget and read cap, bucket `bkt` created.
pub(super) async fn rig(tag: &str, slow_max: u64, read_max: u64) -> Rig {
    let dir = tmp(tag);
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    set_slow(&store, "proj", slow_max, read_max);
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.clone().into_router();
    let rig = Rig {
        dir,
        svc,
        app,
        akid: a.access_key_id,
        secret: a.secret_key,
    };
    let (st, _) = rig
        .send(signed("PUT", "/bkt", &rig.akid, &rig.secret, ""))
        .await;
    assert_eq!(st, StatusCode::OK);
    rig
}

pub(super) fn set_slow(store: &Store, id: &str, slow_max: u64, read_max: u64) {
    let mut q = DEFAULT_QUOTA;
    q.slow_storage_bytes_max = slow_max;
    q.slow_read_bytes_per_month = read_max;
    store.set_quota(id, &q).unwrap();
}

impl Rig {
    pub async fn send(&self, req: Request) -> (StatusCode, String) {
        status_body(self.app.clone().oneshot(req).await.unwrap()).await
    }

    /// PUT `path` with `body`, signing `x-amz-storage-class` when given (S3 refuses an
    /// unsigned `x-amz-*` header).
    pub async fn put(&self, path: &str, body: &str, class: Option<&str>) -> (StatusCode, String) {
        self.send(put_as(path, body, class, &self.akid, &self.secret))
            .await
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn put_as(
    path: &str,
    body: &str,
    class: Option<&str>,
    akid: &str,
    secret: &str,
) -> Request {
    let extra: Vec<(&str, &str)> = class
        .map(|c| ("x-amz-storage-class", c))
        .into_iter()
        .collect();
    let (auth, amzd) = sigv4::sign_header_with(
        "PUT",
        "storage.test",
        path,
        &[],
        "UNSIGNED-PAYLOAD",
        &extra,
        akid,
        secret,
        "us-east-1",
        now_secs(),
    );
    let mut b = HttpRequest::builder()
        .method("PUT")
        .uri(path)
        .header("host", "storage.test")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        .header("content-length", body.len().to_string());
    if let Some(c) = class {
        b = b.header("x-amz-storage-class", c);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

fn presigned_get(rig: &Rig, path: &str, expires: u64) -> Request {
    presigned_get_at(rig, path, expires, now_secs())
}

/// [`presigned_get`], signed as of `signed_at`.
fn presigned_get_at(rig: &Rig, path: &str, expires: u64, signed_at: u64) -> Request {
    let url = sigv4::presign(
        "GET",
        "storage.test",
        path,
        &rig.akid,
        &rig.secret,
        "us-east-1",
        expires,
        signed_at,
    );
    HttpRequest::builder()
        .method("GET")
        .uri(url)
        .header("host", "storage.test")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn slow_write_is_refused_while_the_project_has_no_slow_budget() {
    let rig = rig("slow-off", 0, 0).await;
    let (st, body) = rig.put("/bkt/a", "hello", Some("STANDARD_IA")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("InvalidStorageClass"), "{body}");
    // Standard writes are untouched.
    assert_eq!(rig.put("/bkt/a", "hello", None).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_slow_set_forces_the_class_and_its_refusal() {
    let rig = rig("slow-forced", 0, 0).await;
    let mut b = BTreeMap::new();
    b.insert("bkt".to_string(), vec!["cold/".to_string()]);
    rig.svc
        .control
        .set_project_slow_set("proj", &SlowSet::new(b).unwrap())
        .unwrap();
    // No header: the config makes it slow, and a project without budget refuses it rather than
    // quietly land it on local disk.
    let (st, body) = rig.put("/bkt/cold/x", "abc", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("InvalidStorageClass"), "{body}");
    // Asking for STANDARD can't opt out either.
    assert_eq!(
        rig.put("/bkt/cold/x", "abc", Some("STANDARD")).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(rig.put("/bkt/warm/x", "abc", None).await.0, StatusCode::OK);

    set_slow(&rig.svc.control, "proj", 100, 0);
    assert_eq!(rig.put("/bkt/cold/x", "abc", None).await.0, StatusCode::OK);
    let entry = rig.svc.project_entry("proj").await.unwrap();
    let t = entry.store.tier_usage().await.unwrap();
    assert_eq!(t.slow_pending_bytes, 3, "{t:?}");
}

#[tokio::test]
async fn slow_writes_stop_at_the_projects_budget() {
    let rig = rig("slow-cap", 10, 0).await;
    assert_eq!(
        rig.put("/bkt/a", "123456", Some("STANDARD_IA")).await.0,
        StatusCode::OK
    );
    let (st, body) = rig.put("/bkt/b", "12345", Some("STANDARD_IA")).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{body}");
    assert!(body.contains("QuotaExceeded"), "{body}");
    assert_eq!(
        rig.put("/bkt/b", "1234", Some("STANDARD_IA")).await.0,
        StatusCode::OK
    );
    // Full: even an empty slow object needs a byte of room.
    assert_eq!(
        rig.put("/bkt/c", "", Some("STANDARD_IA")).await.0,
        StatusCode::INSUFFICIENT_STORAGE
    );
}

#[tokio::test]
async fn the_cap_is_the_tenants_across_its_projects() {
    let rig = rig("slow-tenant", 10, 0).await;
    let control = &rig.svc.control;
    mk_project(control, "proj2", "tenant-x");
    set_slow(control, "proj2", 10, 0);
    // Another tenant's budget is no help.
    mk_project(control, "other", "tenant-y");
    set_slow(control, "other", 1000, 0);
    let k2 = control.create_access_key("proj2", "tenant-x", "").unwrap();
    let send2 = |path: &str, body: &str| {
        put_as(
            path,
            body,
            Some("STANDARD_IA"),
            &k2.access_key_id,
            &k2.secret_key,
        )
    };
    assert_eq!(
        rig.send(signed(
            "PUT",
            "/bkt2",
            &k2.access_key_id,
            &k2.secret_key,
            ""
        ))
        .await
        .0,
        StatusCode::OK
    );

    // One project may use the pooled 20 bytes...
    assert_eq!(
        rig.put("/bkt/a", "123456789012345", Some("STANDARD_IA"))
            .await
            .0,
        StatusCode::OK
    );
    // ...and the other sees them.
    assert_eq!(
        rig.send(send2("/bkt2/a", "123456")).await.0,
        StatusCode::INSUFFICIENT_STORAGE
    );
    assert_eq!(rig.send(send2("/bkt2/a", "12345")).await.0, StatusCode::OK);
    assert_eq!(
        rig.put("/bkt/b", "1", Some("STANDARD_IA")).await.0,
        StatusCode::INSUFFICIENT_STORAGE
    );
}

/// Initiate parts and complete; returns the complete request for `path`.
async fn staged_upload(rig: &Rig, path: &str, part: &str) -> Result<Request, (StatusCode, String)> {
    let (uid, xml) = stage(rig, path, part).await?;
    Ok(signed_q(
        "POST",
        path,
        &[("uploadId", uid.as_str())],
        &rig.akid,
        &rig.secret,
        &xml,
    ))
}

/// Initiate a slow upload of `path` and stage `part` as its part 1: its upload id and the
/// complete's body.
async fn stage(
    rig: &Rig,
    path: &str,
    part: &str,
) -> Result<(String, String), (StatusCode, String)> {
    let mut init = signed_q("POST", path, &[("uploads", "")], &rig.akid, &rig.secret, "");
    init.headers_mut().insert(
        "x-amz-storage-class",
        HeaderValue::from_static("STANDARD_IA"),
    );
    let (st, body) = rig.send(init).await;
    if st != StatusCode::OK {
        return Err((st, body));
    }
    let uid = body
        .split("<UploadId>")
        .nth(1)
        .unwrap()
        .split('<')
        .next()
        .unwrap()
        .to_string();
    let q = [("partNumber", "1"), ("uploadId", uid.as_str())];
    let resp = rig
        .app
        .clone()
        .oneshot(signed_q("PUT", path, &q, &rig.akid, &rig.secret, part))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let etag = hdr(&resp, "etag").unwrap();
    let xml = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{etag}</ETag></Part></CompleteMultipartUpload>"
    );
    Ok((uid, xml))
}

/// The gate and the engine must act on the same upload: a complete naming `uploadId` twice
/// (the gate reads one, the engine another) is refused, and one whose upload can't be read is
/// refused rather than let through uncharged.
#[tokio::test]
async fn a_complete_can_name_only_one_upload_and_one_it_can_read() {
    let rig = rig("slow-mpu-dup", 10, 0).await;
    let (uid, xml) = stage(&rig, "/bkt/big", "123456789012").await.unwrap();
    for q in [
        [("uploadId", "bogus"), ("uploadId", uid.as_str())],
        [("uploadId", uid.as_str()), ("uploadId", "bogus")],
    ] {
        let (st, body) = rig
            .send(signed_q(
                "POST",
                "/bkt/big",
                &q,
                &rig.akid,
                &rig.secret,
                &xml,
            ))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("more than once"), "{body}");
    }
    let unknown = "0".repeat(uid.len());
    let (st, body) = rig
        .send(signed_q(
            "POST",
            "/bkt/big",
            &[("uploadId", unknown.as_str())],
            &rig.akid,
            &rig.secret,
            &xml,
        ))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    assert!(body.contains("NoSuchUpload"), "{body}");
    // The real upload is still over the cap, and nothing slow landed.
    let (st, body) = rig
        .send(signed_q(
            "POST",
            "/bkt/big",
            &[("uploadId", uid.as_str())],
            &rig.akid,
            &rig.secret,
            &xml,
        ))
        .await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{body}");
    let entry = rig.svc.project_entry("proj").await.unwrap();
    assert_eq!(entry.store.tier_usage().await.unwrap().slow_objects, 0);
}

#[tokio::test]
async fn slow_multipart_is_checked_at_initiate_and_at_complete() {
    let rig = rig("slow-mpu", 10, 0).await;
    // Initiate needs room; complete charges every staged byte.
    let complete = staged_upload(&rig, "/bkt/big", "123456789012")
        .await
        .unwrap();
    let (st, body) = rig.send(complete).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{body}");
    let complete = staged_upload(&rig, "/bkt/fits", "1234567890")
        .await
        .unwrap();
    assert_eq!(rig.send(complete).await.0, StatusCode::OK);
    // Full: an initiate is refused.
    let (st, body) = staged_upload(&rig, "/bkt/more", "1").await.err().unwrap();
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{body}");
}

#[tokio::test]
async fn slow_multipart_is_refused_without_a_budget() {
    let rig = rig("slow-mpu-off", 0, 0).await;
    let (st, body) = staged_upload(&rig, "/bkt/x", "1").await.err().unwrap();
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("InvalidStorageClass"), "{body}");
}

#[tokio::test]
async fn slow_reads_stop_at_the_monthly_cap_and_are_metered() {
    let rig = rig("slow-reads", 100, 10).await;
    assert_eq!(
        rig.put("/bkt/a", "12345678", Some("STANDARD_IA")).await.0,
        StatusCode::OK
    );
    let (st, body) = rig
        .send(signed("GET", "/bkt/a", &rig.akid, &rig.secret, ""))
        .await;
    assert_eq!((st, body.as_str()), (StatusCode::OK, "12345678"));
    // HEAD reads nothing and is free.
    assert_eq!(
        rig.send(signed("HEAD", "/bkt/a", &rig.akid, &rig.secret, ""))
            .await
            .0,
        StatusCode::OK
    );
    let (st, body) = rig
        .send(signed("GET", "/bkt/a", &rig.akid, &rig.secret, ""))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.contains("QuotaExceeded") && !body.contains("12345678"),
        "{body}"
    );
    let month = jkbase_control::store::month_start_epoch(now_secs());
    let mtd = rig.svc.control.sum_month_to_date("proj", month).unwrap();
    assert_eq!(mtd.slow_read_bytes, 8);
    // Standard objects are not slow reads.
    assert_eq!(rig.put("/bkt/s", "12345678", None).await.0, StatusCode::OK);
    assert_eq!(
        rig.send(signed("GET", "/bkt/s", &rig.akid, &rig.secret, ""))
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn slow_reads_are_off_while_the_read_cap_is_zero() {
    let rig = rig("slow-reads-off", 100, 0).await;
    assert_eq!(
        rig.put("/bkt/a", "1", Some("STANDARD_IA")).await.0,
        StatusCode::OK
    );
    let (st, body) = rig
        .send(signed("GET", "/bkt/a", &rig.akid, &rig.secret, ""))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn a_slow_objects_signed_link_lives_an_hour_at_most() {
    let rig = rig("slow-presign", 100, 1000).await;
    assert_eq!(
        rig.put("/bkt/a", "abc", Some("STANDARD_IA")).await.0,
        StatusCode::OK
    );
    assert_eq!(rig.put("/bkt/s", "abc", None).await.0, StatusCode::OK);
    let (st, body) = rig.send(presigned_get(&rig, "/bkt/a", 7200)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.contains("AuthorizationQueryParametersError") && !body.contains("abc<"),
        "{body}"
    );
    assert_eq!(
        rig.send(presigned_get(&rig, "/bkt/a", 3600)).await,
        (StatusCode::OK, "abc".to_string())
    );
    // SigV4 takes a date up to 300 s ahead; the life still counts from now, not that date.
    let ahead = now_secs() + 290;
    let (st, body) = rig
        .send(presigned_get_at(&rig, "/bkt/a", 3600, ahead))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        rig.send(presigned_get_at(&rig, "/bkt/a", 3000, ahead))
            .await
            .0,
        StatusCode::OK
    );
    // A standard object's link keeps the usual limit.
    assert_eq!(
        rig.send(presigned_get(&rig, "/bkt/s", 7200)).await.0,
        StatusCode::OK
    );
}

/// No anonymous path reads a slow object: today the S3 front has no public access at all, and
/// a public-read feature must keep STANDARD_IA out of it (design, "Abuse").
#[tokio::test]
async fn an_anonymous_read_of_a_slow_object_serves_nothing() {
    let rig = rig("slow-anon", 100, 1000).await;
    assert_eq!(
        rig.put("/bkt/a", "secret-bytes", Some("STANDARD_IA"))
            .await
            .0,
        StatusCode::OK
    );
    for method in ["GET", "HEAD"] {
        let req = HttpRequest::builder()
            .method(method)
            .uri("/bkt/a")
            .header("host", "storage.test")
            .body(Body::empty())
            .unwrap();
        let (st, body) = rig.send(req).await;
        assert!(st.is_client_error(), "{method}: {st}");
        assert!(!body.contains("secret-bytes"), "{body}");
    }
    let month = jkbase_control::store::month_start_epoch(now_secs());
    assert_eq!(
        rig.svc
            .control
            .sum_month_to_date("proj", month)
            .unwrap()
            .slow_read_bytes,
        0
    );
}

#[tokio::test]
async fn the_console_applies_the_same_class_budget_and_read_cap() {
    let rig = rig("slow-console", 10, 0).await;
    let tok = mk_tenant_token(&rig.svc.control, "tenant-x");
    let put = |key: &str, body: &str| {
        let mut r = bearer(
            "PUT",
            &format!("/_console/projects/proj/buckets/bkt/object?key={key}"),
            &tok,
            "text/plain",
            body,
        );
        r.headers_mut().insert(
            "x-amz-storage-class",
            HeaderValue::from_static("STANDARD_IA"),
        );
        r
    };
    assert_eq!(rig.send(put("a", "12345")).await.0, StatusCode::OK);
    let (st, body) = rig.send(put("b", "123456")).await;
    assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{body}");
    let (st, body) = rig
        .send(bearer(
            "GET",
            "/_console/projects/proj/buckets/bkt/objects",
            &tok,
            "",
            "",
        ))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("\"storage_class\":\"STANDARD_IA\""), "{body}");
    let (st, body) = rig
        .send(bearer(
            "GET",
            "/_console/projects/proj/buckets/bkt/object?key=a",
            &tok,
            "",
            "",
        ))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.contains("12345"), "{body}");
}

/// Slow bytes waiting for the mover are capped per project, with a retryable refusal; a write
/// is never refused while nothing waits, so an object over the cap still goes in alone.
#[tokio::test]
async fn slow_writes_pause_while_too_much_waits_to_move() {
    let rig = rig("slow-waiting", 1000, 0).await;
    rig.svc.slow_budgets.set_waiting_cap(5);
    assert_eq!(
        rig.put("/bkt/big", "12345678", Some("STANDARD_IA")).await.0,
        StatusCode::OK,
        "nothing waited"
    );
    let (st, body) = rig.put("/bkt/b", "1", Some("STANDARD_IA")).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("SlowDown"), "{body}");
    // Standard writes are not the slow tier's to pause.
    assert_eq!(rig.put("/bkt/std", "1", None).await.0, StatusCode::OK);
}
