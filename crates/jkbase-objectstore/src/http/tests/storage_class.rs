use super::*;

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    body_str(app.clone().oneshot(req).await.unwrap()).await
}

fn put(uri: &str, class: Option<&str>, body: &str) -> Request<Body> {
    let mut b = Request::put(uri);
    if let Some(c) = class {
        b = b.header(STORAGE_CLASS, c);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

/// The class set by `x-amz-storage-class` is echoed as S3 does: the header on GET/HEAD
/// only for a non-standard class, `<StorageClass>` on every listed object.
#[tokio::test]
async fn storage_class_round_trips_over_http() {
    let (s, dir) = store();
    let app = router(s);
    send(&app, put("/bkt", None, "")).await;
    let (st, _, _) = send(&app, put("/bkt/slow", Some("STANDARD_IA"), "cold")).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = send(&app, put("/bkt/std", Some("STANDARD"), "warm")).await;
    assert_eq!(st, StatusCode::OK);
    send(&app, put("/bkt/plain", None, "x")).await;

    for method in ["GET", "HEAD"] {
        let req = |k: &str| {
            Request::builder()
                .method(method)
                .uri(format!("/bkt/{k}"))
                .body(Body::empty())
                .unwrap()
        };
        let (_, h, _) = send(&app, req("slow")).await;
        assert_eq!(h.get(STORAGE_CLASS).unwrap(), "STANDARD_IA", "{method}");
        for k in ["std", "plain"] {
            let (_, h, _) = send(&app, req(k)).await;
            assert!(h.get(STORAGE_CLASS).is_none(), "{method} {k}");
        }
    }
    let (_, _, body) = send(&app, Request::get("/bkt/slow").body(Body::empty()).unwrap()).await;
    assert_eq!(body, "cold");

    for uri in ["/bkt", "/bkt/", "/bkt?delimiter=/"] {
        let (_, _, xml) = send(&app, Request::get(uri).body(Body::empty()).unwrap()).await;
        assert!(
            xml.contains("<Key>slow</Key><LastModified>")
                && xml.contains("<StorageClass>STANDARD_IA</StorageClass>"),
            "{xml}"
        );
        assert_eq!(
            xml.matches("<StorageClass>STANDARD</StorageClass>").count(),
            2,
            "{xml}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A class jkbase doesn't offer is S3's `InvalidStorageClass`, refused before the body
/// is stored, on a PUT and on a multipart initiate.
#[tokio::test]
async fn unknown_storage_class_is_refused() {
    let (s, dir) = store();
    let app = router(s.clone());
    send(&app, put("/bkt/", None, "")).await;
    for class in ["GLACIER", "standard_ia", "ONEZONE_IA", ""] {
        let (st, _, xml) = send(&app, put("/bkt/k", Some(class), "data")).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{class}");
        assert!(xml.contains("<Code>InvalidStorageClass</Code>"), "{xml}");
        let req = Request::post("/bkt/k?uploads")
            .header(STORAGE_CLASS, class)
            .body(Body::empty())
            .unwrap();
        let (st, _, xml) = send(&app, req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{class}");
        assert!(xml.contains("<Code>InvalidStorageClass</Code>"), "{xml}");
    }
    assert!(s.object_size("bkt", "k").await.unwrap().is_none());
    assert!(s.list_multipart_uploads("bkt").await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The class is taken at initiate and applied at complete; the part requests' headers
/// don't change it.
#[tokio::test]
async fn multipart_takes_its_class_at_initiate() {
    let (s, dir) = store();
    let app = router(s.clone());
    send(&app, put("/bkt", None, "")).await;
    let req = Request::post("/bkt/mp?uploads")
        .header(STORAGE_CLASS, "STANDARD_IA")
        .body(Body::empty())
        .unwrap();
    let (_, _, xml) = send(&app, req).await;
    let uid = between(&xml, "<UploadId>", "</UploadId>");
    let (st, _, _) = send(
        &app,
        put(
            &format!("/bkt/mp?uploadId={uid}&partNumber=1"),
            Some("STANDARD"),
            "part",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let complete = "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber></Part>\
                    </CompleteMultipartUpload>";
    let req = Request::post(format!("/bkt/mp?uploadId={uid}"))
        .body(Body::from(complete))
        .unwrap();
    let (st, _, _) = send(&app, req).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        s.head_object("bkt", "mp").await.unwrap().storage_class,
        StorageClass::StandardIa
    );
    let (_, h, _) = send(&app, Request::head("/bkt/mp").body(Body::empty()).unwrap()).await;
    assert_eq!(h.get(STORAGE_CLASS).unwrap(), "STANDARD_IA");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The two tier errors map to S3's codes; the unavailable tier is retryable (503).
#[tokio::test]
async fn tier_errors_map_to_s3_codes() {
    let (st, _, xml) = body_str(s3_error(ObjectError::SlowTierUnavailable)).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert!(xml.contains("<Code>ServiceUnavailable</Code>"), "{xml}");
    let (st, _, xml) = body_str(s3_error(ObjectError::InvalidStorageClass("X".into()))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(xml.contains("<Code>InvalidStorageClass</Code>"), "{xml}");
}

/// A remote copy that can't be read: the reader's error.
struct LostRemote;

#[async_trait::async_trait]
impl crate::RemoteReader for LostRemote {
    async fn read(
        &self,
        _id: &str,
        _placement: &crate::RemotePlacement,
        _offset: u64,
        _len: u64,
    ) -> std::io::Result<crate::segments::ByteStream> {
        Err(std::io::Error::other("every copy failed"))
    }
}

/// A slow object whose remote copies all fail is a 500 InternalError before any byte, for a
/// whole read and a range alike: never a 200 with an empty or short body.
#[tokio::test]
async fn a_lost_remote_copy_is_an_internal_error_not_an_empty_body() {
    let dir = std::env::temp_dir().join(format!("jkb-objhttp-lost-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let opts = crate::OpenOptions {
        remote_reader: Some(Arc::new(LostRemote)),
        ..Default::default()
    };
    let s = Arc::new(ObjectStore::open_with(&dir, opts).unwrap());
    let app = router(s.clone());
    send(&app, put("/bkt", None, "")).await;
    send(&app, put("/bkt/k", Some("STANDARD_IA"), "cold bytes")).await;
    let job = s.next_to_move(None, 1).await.unwrap().remove(0);
    let id = crate::new_segment_id();
    let copies = vec![crate::RemoteCopy {
        target: "use".into(),
        object_id: "0".repeat(32),
        version_id: "1".into(),
        sealed_len: 1,
    }];
    s.add_remote_pending(&id, 10, &copies).await.unwrap();
    let new = crate::SegRef {
        id,
        size: 10,
        remote: Some(crate::RemotePlacement { copies, written: 1 }),
    };
    let expected: Vec<String> = job.segments.iter().map(|g| g.id.clone()).collect();
    s.swap_to_remote("bkt", "k", &expected, &[new])
        .await
        .unwrap();

    for range in [None, Some("bytes=2-4")] {
        let mut req = Request::get("/bkt/k");
        if let Some(r) = range {
            req = req.header(header::RANGE, r);
        }
        let (st, _, body) = send(&app, req.body(Body::empty()).unwrap()).await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{range:?}");
        assert!(body.contains("<Code>InternalError</Code>"), "{body}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
