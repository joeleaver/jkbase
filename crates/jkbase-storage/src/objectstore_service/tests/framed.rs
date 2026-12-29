//! `aws-chunked` uploads through the SigV4 front: signed chunks, and quota by decoded size.

use super::*;
use jkbase_objectstore::sigv4::{ChunkSigner, sha256_hex};

/// A signed `PUT` of a framed body. `body` makes it from the request's own signature.
fn framed(
    path: &str,
    query: &[(String, String)],
    (akid, secret): (&str, &str),
    hash: &str,
    trailer: Option<&str>,
    len: usize,
    body: impl Fn(ChunkSigner) -> String,
) -> Request {
    let (auth, amzd) = sigv4::sign_header(
        "PUT",
        "storage.test",
        path,
        query,
        hash,
        akid,
        secret,
        "us-east-1",
        now_secs(),
    );
    let body = body(ChunkSigner::seeded_by(&auth, &amzd, secret).unwrap());
    let query: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut req = HttpRequest::builder()
        .method("PUT")
        .uri(format!("{path}?{}", query.join("&")))
        .header("host", "storage.test")
        .header("authorization", auth)
        .header("x-amz-date", amzd)
        .header("content-encoding", "aws-chunked")
        .header("x-amz-content-sha256", hash)
        .header("x-amz-decoded-content-length", len)
        .header("content-length", body.len());
    if let Some(trailer) = trailer {
        req = req.header("x-amz-trailer", trailer);
    }
    req.body(Body::from(body)).unwrap()
}

#[tokio::test]
async fn framed_put_and_part_count_their_decoded_size() {
    let dir = tmp("framed");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let k = store.create_access_key("proj", "tenant-x", "").unwrap();
    let auth = (k.access_key_id.as_str(), k.secret_key.as_str());
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store,
        "storage.test".to_string(),
        Default::default(),
    ));
    let app = svc.clone().into_router();
    let send = |req: Request| {
        let app = app.clone();
        async move { status_body(app.oneshot(req).await.unwrap()).await }
    };
    let reserved = || {
        let entry = svc.projects.lock().unwrap()["proj"].clone();
        let usage = entry.usage.lock().unwrap();
        usage.reserved_bytes
    };
    let made = send(signed("PUT", "/bkt", auth.0, auth.1, "")).await;
    assert_eq!(made.0, StatusCode::OK);
    // No re-walk of the disk from here on: it would fold what is reserved into the sample.
    {
        let entry = svc.projects.lock().unwrap()["proj"].clone();
        let mut usage = entry.usage.lock().unwrap();
        usage.sampled_at = std::time::Instant::now() + std::time::Duration::from_secs(3600);
    }

    // As the AWS CLI 2.44 sends it.
    let cli = "9\r\n123456789\r\n0\r\nx-amz-checksum-crc64nvme:rosUhgp5mIg=\r\n\r\n";
    let unsigned = "STREAMING-UNSIGNED-PAYLOAD-TRAILER";
    let crc64 = Some("x-amz-checksum-crc64nvme");
    let before = reserved();
    let put = framed("/bkt/a", &[], auth, unsigned, crc64, 9, |_| cli.into());
    assert_eq!(send(put).await, (StatusCode::OK, String::new()));
    assert_eq!(reserved() - before, 9);

    // Signed chunks, as the AWS SDK for Java sends them over plain HTTP.
    let chunked = |mut signer: ChunkSigner| {
        let first = signer.sign_chunk(&sha256_hex(b"123456789"));
        let last = signer.sign_chunk(&sha256_hex(b""));
        format!("9;chunk-signature={first}\r\n123456789\r\n0;chunk-signature={last}\r\n\r\n")
    };
    let hash = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD";
    let put = framed("/bkt/b", &[], auth, hash, None, 9, chunked);
    assert_eq!(send(put).await, (StatusCode::OK, String::new()));
    assert_eq!(reserved() - before, 18);

    // Refused: nothing stored, nothing counted.
    let forged = |signer| chunked(signer).replace("123456789", "123456780");
    let (st, xml) = send(framed("/bkt/c", &[], auth, hash, None, 9, forged)).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{xml}");
    assert_eq!(reserved() - before, 18);

    let query = [("uploads", "")];
    let (_, xml) = send(signed_q("POST", "/bkt/p", &query, auth.0, auth.1, "")).await;
    let id = xml.split_once("<UploadId>").unwrap().1;
    let id = id.split_once("</UploadId>").unwrap().0;
    let query: [(String, String); 2] =
        [("partNumber", "1"), ("uploadId", id)].map(|(k, v)| (k.into(), v.into()));
    let part = framed("/bkt/p", &query, auth, unsigned, crc64, 9, |_| cli.into());
    assert_eq!(send(part).await, (StatusCode::OK, String::new()));
    assert_eq!(reserved() - before, 27);
    let list = "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber></Part>\
                </CompleteMultipartUpload>";
    let query = [("uploadId", id)];
    let (st, xml) = send(signed_q("POST", "/bkt/p", &query, auth.0, auth.1, list)).await;
    assert_eq!(st, StatusCode::OK, "{xml}");

    for (key, stored) in [
        ("/bkt/a", Some("123456789")),
        ("/bkt/b", Some("123456789")),
        ("/bkt/c", None),
        ("/bkt/p", Some("123456789")),
    ] {
        let (st, body) = send(signed("GET", key, auth.0, auth.1, "")).await;
        assert_eq!((st == StatusCode::OK).then_some(body.as_str()), stored);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
