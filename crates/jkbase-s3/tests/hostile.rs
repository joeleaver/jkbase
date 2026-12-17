//! The provider is untrusted: these play a scripted, misbehaving S3 over local HTTP and check
//! that every answer is bounded, checked and refused cleanly.

use jkbase_s3::{S3Client, S3Config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serve `replies` in order, one request per connection, then stop. Each reply is raw HTTP;
/// a reply without `content-length` is ended by closing the connection.
async fn provider(replies: Vec<Vec<u8>>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        for reply in replies {
            let (mut s, _) = l.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
            }
            let _ = s.write_all(&reply).await;
            let _ = s.shutdown().await;
        }
    });
    format!("http://{addr}")
}

fn client(endpoint: String) -> S3Client {
    S3Client::new(S3Config {
        endpoint,
        region: "r".into(),
        bucket: "b".into(),
        access_key: "AK".into(),
        secret_key: "SK".into(),
        allow_http: true,
        forbid_host: None,
    })
    .unwrap()
}

fn reply(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut r = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
    for h in headers {
        r.push_str(h);
        r.push_str("\r\n");
    }
    r.push_str("\r\n");
    let mut r = r.into_bytes();
    r.extend_from_slice(body);
    r
}

fn sized(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let len = format!("content-length: {}", body.len());
    let mut h = headers.to_vec();
    h.push(&len);
    reply(status, &h, body)
}

#[tokio::test]
async fn downloads_must_be_exactly_the_expected_size() {
    let dir = tempfile::tempdir().unwrap();
    let c = client(
        provider(vec![
            sized("200 OK", &[], b"12345"),        // declares the wrong size
            reply("200 OK", &[], b"123"),          // no length, ends short
            reply("200 OK", &[], &[7u8; 100_000]), // no length, runs long
            reply("200 OK", &[], b"abcd"),         // right
            reply("200 OK", &[], b"abcd"),         // right, but the file exists
        ])
        .await,
    );
    for n in 0..3 {
        let dst = dir.path().join(format!("f{n}"));
        assert!(c.get_to_file("k", "v", &dst, 4).await.is_err(), "case {n}");
        assert!(!dst.exists());
    }
    let dst = dir.path().join("ok");
    c.get_to_file("k", "v", &dst, 4).await.unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), b"abcd");
    assert!(c.get_to_file("k", "v", &dst, 4).await.is_err());
    assert_eq!(std::fs::read(&dst).unwrap(), b"abcd");
    // No temp file survives any of it.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn ranges_must_be_the_bytes_asked_for() {
    let c = client(
        provider(vec![
            // The whole (huge) object instead of a range: refused once past the range, unread.
            reply("200 OK", &[], &vec![1u8; 4 << 20]),
            // 206, right length, wrong offset.
            sized(
                "206 Partial Content",
                &["content-range: bytes 0-3/100"],
                b"wxyz",
            ),
            // 206 without a content-range.
            sized("206 Partial Content", &[], b"wxyz"),
            // 200 for a range that doesn't start at 0.
            sized("200 OK", &[], b"wxyz"),
            sized(
                "206 Partial Content",
                &["content-range: bytes 10-13/100"],
                b"wxyz",
            ),
        ])
        .await,
    );
    assert!(c.get_range("k", "v", 0..4).await.is_err());
    assert!(c.get_range("k", "v", 10..14).await.is_err());
    assert!(c.get_range("k", "v", 10..14).await.is_err());
    assert!(c.get_range("k", "v", 10..14).await.is_err());
    assert_eq!(&c.get_range("k", "v", 10..14).await.unwrap()[..], b"wxyz");
}

#[tokio::test]
async fn bodies_are_bounded() {
    let huge = vec![b'x'; 40 << 20];
    let mut msg = b"<Error><Code>AccessDenied</Code><Message>".to_vec();
    msg.extend_from_slice("é".repeat(10_000).as_bytes());
    msg.extend_from_slice(b"</Message></Error>");
    let c = client(
        provider(vec![
            reply("403 Forbidden", &[], &msg), // long multi-byte message: no panic
            reply("200 OK", &[], &huge),       // a listing page past its cap
            sized("200 OK", &[], &huge[..(2 << 20)]), // a retention answer past its cap
            reply("200 OK", &[], &huge),       // get_bytes past its max
        ])
        .await,
    );
    let e = c.get_bytes("k", "v", 10).await.unwrap_err();
    assert_eq!(e.code(), Some("AccessDenied"));
    assert!(c.list_versions("", 10).await.is_err());
    assert!(c.get_retention("k", "v").await.is_err());
    assert!(c.get_bytes("k", "v", 1 << 20).await.is_err());
}

fn page(key: &str, marker: (&str, &str)) -> Vec<u8> {
    let x = format!(
        "<ListVersionsResult><IsTruncated>true</IsTruncated>\
         <NextKeyMarker>{}</NextKeyMarker><NextVersionIdMarker>{}</NextVersionIdMarker>\
         <Version><Key>{key}</Key><VersionId>v</VersionId><IsLatest>true</IsLatest>\
         <LastModified>2026-12-17T10:00:00Z</LastModified><Size>1</Size></Version>\
         </ListVersionsResult>",
        marker.0, marker.1
    );
    sized("200 OK", &[], x.as_bytes())
}

#[tokio::test]
async fn a_listing_that_cycles_is_refused() {
    let c = client(
        provider(vec![
            page("a", ("a", "1")),
            page("a", ("a", "2")),
            page("a", ("a", "1")),
        ])
        .await,
    );
    let e = c.list_versions("", 1000).await.unwrap_err();
    assert!(e.to_string().contains("did not advance"), "{e}");
}

#[tokio::test]
async fn deletes_need_a_real_version() {
    let c = client("http://127.0.0.1:9".into());
    for v in ["", "null"] {
        assert!(c.delete_version("k", v).await.is_err());
    }
    // Keys that would address the bucket, or be rewritten in transit, never leave.
    for k in ["", "..", "a/./b"] {
        assert!(c.delete_version(k, "v").await.is_err());
    }
}
