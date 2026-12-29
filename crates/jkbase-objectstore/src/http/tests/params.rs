//! A query parameter nobody acts on never turns a request into another one.

use super::create_only::send;
use super::*;

#[tokio::test]
async fn an_unknown_parameter_never_changes_a_file() {
    let (s, dir) = store();
    let app = router(s);
    send(&app, "PUT", "/bkt", &[], "").await;
    send(&app, "PUT", "/bkt/k", &[], "kept").await;
    send(&app, "PUT", "/empty", &[], "").await;
    for (method, uri) in [
        ("PUT", "/bkt/k?tagging"),
        ("PUT", "/bkt/k?tagging="),
        ("PUT", "/bkt/k?%74agging"),
        ("PUT", "/bkt/k?acl&x-id=PutObjectAcl"),
        ("PUT", "/bkt/k?retention"),
        ("PUT", "/bkt/k?legal-hold"),
        ("PUT", "/bkt/k?uploadId=u"),
        ("PUT", "/bkt/k?partNumber=1"),
        ("PUT", "/bkt/k?uploads"),
        ("PUT", "/bkt/k?anything=1"),
        ("POST", "/bkt/k?uploads&uploadId=u"),
        ("POST", "/bkt/k?restore"),
        ("DELETE", "/bkt/k?tagging"),
        ("DELETE", "/bkt/k?versionId=v"),
        ("DELETE", "/bkt/k?anything"),
        ("DELETE", "/empty?policy"),
        ("DELETE", "/empty?lifecycle"),
        ("DELETE", "/empty?cors"),
        ("PUT", "/new?versioning"),
        ("PUT", "/new?cors"),
        ("GET", "/bkt/k?tagging"),
        ("GET", "/bkt/k?acl"),
        ("GET", "/bkt/k?versionId=v"),
        ("GET", "/bkt/k?uploadId=u"),
        ("GET", "/bkt/k?partNumber=2"),
        ("GET", "/bkt?versions"),
        ("GET", "/bkt?policy"),
    ] {
        let (st, xml) = send(&app, method, uri, &[], "<Tagging/>").await;
        assert_eq!(st, StatusCode::NOT_IMPLEMENTED, "{method} {uri}");
        assert!(xml.contains("<Code>NotImplemented</Code>"), "{uri}: {xml}");
    }
    assert_eq!(send(&app, "GET", "/bkt/k", &[], "").await.1, "kept");
    assert_eq!(send(&app, "HEAD", "/empty", &[], "").await.0, 200);
    assert_eq!(send(&app, "HEAD", "/new", &[], "").await.0, 404);

    // What clients add to the requests we serve.
    for (method, uri) in [
        ("GET", "/?x-id=ListBuckets&max-buckets=1000"),
        ("GET", "/bkt?location"),
        ("GET", "/bkt?versioning"),
        ("GET", "/bkt?uploads"),
        ("GET", "/bkt?list-type=2&encoding-type=url&fetch-owner=true"),
        ("GET", "/bkt/k?partNumber=1&x-id=GetObject"),
        ("GET", "/bkt/k?response-content-disposition=attachment&v=2"),
        (
            "PUT",
            "/bkt/k2?x-id=PutObject&X-Amz-Expires=9&x-amz-acl=private",
        ),
    ] {
        let (st, xml) = send(&app, method, uri, &[], "").await;
        assert_eq!(st, StatusCode::OK, "{method} {uri}: {xml}");
    }
    let (st, _) = send(&app, "DELETE", "/bkt/k2?x-id=DeleteObject", &[], "").await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let _ = std::fs::remove_dir_all(&dir);
}
