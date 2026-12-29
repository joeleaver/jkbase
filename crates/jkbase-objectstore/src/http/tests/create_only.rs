//! `If-None-Match: *`, the conditions refused, and the SHA-256 each write leaves.

use super::*;
use crate::{ObjectChangedHook, OpenOptions};
use axum::body::Bytes;
use sha2::Sha256;
use tokio::sync::Barrier;

fn sha(bytes: &[u8]) -> Option<String> {
    Some(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = app.clone().oneshot(req.body(body.into()).unwrap()).await;
    let (st, _, body) = body_str(resp.unwrap()).await;
    (st, body)
}

const STAR: (&str, &str) = ("if-none-match", "*");

/// A store that counts what its server is told of changes: each would purge the CDN.
fn told() -> (Arc<ObjectStore>, Router, Arc<AtomicU64>, std::path::PathBuf) {
    let (s, dir) = store();
    let told = Arc::new(AtomicU64::new(0));
    let n = told.clone();
    let hook: ObjectChangedHook = Arc::new(move |_, _, _| {
        n.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let opts = OpenOptions {
        on_object_changed: Some(hook),
        ..Default::default()
    };
    drop(ObjectStore::open_with(&dir, opts).unwrap());
    let app = router(s.clone());
    (s, app, told, dir)
}

#[tokio::test]
async fn a_taken_name_is_refused_and_nothing_changes() {
    let (s, app, told, dir) = told();
    send(&app, "PUT", "/bkt", &[], "").await;
    assert_eq!(
        send(&app, "PUT", "/bkt/k", &[STAR], "first").await.0,
        StatusCode::OK
    );
    let was = s.head_object("bkt", "k").await.unwrap();
    assert_eq!(was.sha256, sha(b"first"));
    // An empty object is an object.
    send(&app, "PUT", "/bkt/empty", &[STAR], "").await;
    assert_eq!(
        s.head_object("bkt", "empty").await.unwrap().sha256,
        sha(b"")
    );

    let (_, xml) = send(&app, "POST", "/bkt/k?uploads", &[], "").await;
    let uid = between(&xml, "<UploadId>", "</UploadId>");
    let part = format!("/bkt/k?uploadId={uid}&partNumber=1");
    send(&app, "PUT", &part, &[], "in parts").await;
    let list = "<Part><PartNumber>1</PartNumber></Part>";
    let complete = format!("/bkt/k?uploadId={uid}");

    let before = told.load(Ordering::SeqCst);
    for body in ["second", "first"] {
        let (st, xml) = send(&app, "PUT", "/bkt/k", &[STAR], body).await;
        assert_eq!(st, StatusCode::PRECONDITION_FAILED);
        assert!(xml.contains("<Code>PreconditionFailed</Code>"), "{xml}");
    }
    let (st, _) = send(&app, "POST", &complete, &[STAR], list).await;
    assert_eq!(st, StatusCode::PRECONDITION_FAILED);
    assert_eq!(s.head_object("bkt", "k").await.unwrap(), was);
    assert_eq!(told.load(Ordering::SeqCst), before, "nothing to purge");

    // The upload is still there for when the name is free.
    send(&app, "DELETE", "/bkt/k", &[], "").await;
    let (st, xml) = send(&app, "POST", &complete, &[STAR], list).await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    assert_eq!(send(&app, "GET", "/bkt/k", &[], "").await.1, "in parts");
    // Recorded in the background, or now.
    let hash = s.object_sha256("bkt", "k").await.unwrap();
    assert_eq!(Some(&hash), sha(b"in parts").as_ref());
    assert_eq!(s.head_object("bkt", "k").await.unwrap().sha256, Some(hash));
    // A plain PUT still replaces, hash and all.
    send(&app, "PUT", "/bkt/k", &[], "third").await;
    assert_eq!(
        s.head_object("bkt", "k").await.unwrap().sha256,
        sha(b"third")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// All find the name free before their bodies end, so only the commit can decide.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_many_at_once_one_makes_it() {
    const N: usize = 8;
    let (s, dir) = store();
    let app = router(s.clone());
    send(&app, "PUT", "/bkt", &[], "").await;
    let all = Arc::new(Barrier::new(N));
    let puts = (0..N).map(|i| {
        let (app, all) = (app.clone(), all.clone());
        tokio::spawn(async move {
            let body = Body::from_stream(futures_util::stream::once(async move {
                all.wait().await;
                Ok::<_, std::io::Error>(Bytes::from(format!("writer {i}")))
            }));
            send(&app, "PUT", "/bkt/k", &[STAR], body).await.0
        })
    });
    let done = futures_util::future::join_all(puts).await;
    let done: Vec<StatusCode> = done.into_iter().map(Result::unwrap).collect();
    let won: Vec<usize> = (0..N).filter(|&i| done[i] == StatusCode::OK).collect();
    assert_eq!(won.len(), 1, "{done:?}");
    let lost = |st: &&StatusCode| **st == StatusCode::PRECONDITION_FAILED;
    assert_eq!(done.iter().filter(lost).count(), N - 1, "{done:?}");
    let body = format!("writer {}", won[0]);
    assert_eq!(send(&app, "GET", "/bkt/k", &[], "").await.1, body);
    let meta = s.head_object("bkt", "k").await.unwrap();
    assert_eq!(meta.sha256, sha(body.as_bytes()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn conditions_not_supported_are_refused_on_writes() {
    let (s, app, told, dir) = told();
    send(&app, "PUT", "/bkt", &[], "").await;
    send(&app, "PUT", "/bkt/k", &[], "kept").await;
    let (_, xml) = send(&app, "POST", "/bkt/k?uploads", &[], "").await;
    let uid = between(&xml, "<UploadId>", "</UploadId>");
    let part = format!("/bkt/k?uploadId={uid}&partNumber=1");
    let upload = format!("/bkt/k?uploadId={uid}");
    let before = told.load(Ordering::SeqCst);
    type Refused<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
    let refused: &[Refused] = &[
        ("PUT", "/bkt/k", &[("if-none-match", "\"abc\"")]),
        ("PUT", "/bkt/k", &[("if-none-match", "")]),
        ("PUT", "/bkt/k", &[STAR, STAR]),
        ("PUT", "/bkt/new", &[STAR, ("if-match", "*")]),
        ("PUT", "/bkt/k", &[("if-match", "\"abc\"")]),
        ("PUT", "/bkt/k", &[("x-amz-copy-source", "/bkt/other")]),
        ("PUT", "/bkt/k", &[("x-amz-copy-source-if-match", "a")]),
        ("PUT", "/bkt/k?X-Amz-Copy-Source=%2Fbkt%2Fother", &[]),
        ("DELETE", "/bkt/k?x-amz-if-match-size=9", &[]),
        ("PUT", &part, &[STAR]),
        ("PUT", "/bkt2", &[STAR]),
        ("POST", "/bkt/k?uploads", &[STAR]),
        ("POST", &upload, &[("if-match", "\"abc\"")]),
        ("DELETE", "/bkt/k", &[("if-match", "\"abc\"")]),
        ("DELETE", "/bkt/k", &[("x-amz-if-match-size", "9")]),
        ("DELETE", &upload, &[STAR]),
        ("DELETE", "/bkt", &[STAR]),
    ];
    for (method, uri, headers) in refused {
        let (st, xml) = send(&app, method, uri, headers, "x").await;
        assert_eq!(
            st,
            StatusCode::NOT_IMPLEMENTED,
            "{method} {uri} {headers:?}"
        );
        assert!(xml.contains("<Code>NotImplemented</Code>"), "{xml}");
    }
    assert_eq!(told.load(Ordering::SeqCst), before);
    assert!(s.head_object("bkt", "new").await.is_err());
    // Reads go as before, a condition S3 has for them included.
    let (st, body) = send(&app, "GET", "/bkt/k", &[("if-match", "\"abc\"")], "").await;
    assert_eq!((st, body.as_str()), (StatusCode::OK, "kept"));
    let _ = std::fs::remove_dir_all(&dir);
}
