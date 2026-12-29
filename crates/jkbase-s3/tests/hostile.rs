//! The provider is untrusted: these play a scripted, misbehaving S3 over local HTTP and check
//! that every answer is bounded, checked and refused cleanly.

use jkbase_s3::{S3Client, S3Config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// One scripted answer: raw HTTP bytes, or a head followed by spaces forever (a body no
/// uncapped reader would ever finish).
enum Reply {
    Raw(Vec<u8>),
    Endless(Vec<u8>),
}

/// Serve `replies` in order, one request per connection (its body drained), then stop. A
/// reply without `content-length` is ended by closing the connection.
async fn provider(replies: Vec<Reply>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        for reply in replies {
            let (mut s, _) = l.accept().await.unwrap();
            let mut req = Vec::new();
            let mut buf = vec![0u8; 1 << 16];
            let head_end = loop {
                if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break p + 4;
                }
                let n = s.read(&mut buf).await.unwrap();
                if n == 0 {
                    break req.len();
                }
                req.extend_from_slice(&buf[..n]);
            };
            let head = String::from_utf8_lossy(&req[..head_end]).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map_or(0, |v| v.trim().parse().unwrap());
            let mut have = req.len() - head_end;
            while have < len {
                let n = s.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                have += n;
            }
            match reply {
                Reply::Raw(r) => {
                    let _ = s.write_all(&r).await;
                }
                Reply::Endless(head) => {
                    if s.write_all(&head).await.is_ok() {
                        let pad = vec![b' '; 1 << 16];
                        while s.write_all(&pad).await.is_ok() {}
                    }
                }
            }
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

fn reply(status: &str, headers: &[&str], body: &[u8]) -> Reply {
    Reply::Raw(raw(status, headers, body))
}

fn raw(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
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

fn sized(status: &str, headers: &[&str], body: &[u8]) -> Reply {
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

/// A ranged read counts every body byte the provider sent, the bytes of a read refused
/// part-way included: they are billed either way.
#[tokio::test]
async fn a_ranged_read_counts_what_was_sent() {
    let c = client(
        provider(vec![
            sized(
                "206 Partial Content",
                &["content-range: bytes 10-13/100"],
                b"wxyz",
            ),
            // A 206 with no length that never ends: refused once past the range.
            Reply::Endless(
                b"HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-3/100\r\n\r\n".to_vec(),
            ),
        ])
        .await,
    );
    let n = std::sync::atomic::AtomicU64::new(0);
    let got = c.get_range_counted("k", "v", 10..14, &n).await.unwrap();
    assert_eq!(
        (&got[..], n.load(std::sync::atomic::Ordering::Relaxed)),
        (&b"wxyz"[..], 4)
    );
    let n = std::sync::atomic::AtomicU64::new(0);
    assert!(c.get_range_counted("k", "v", 0..4, &n).await.is_err());
    assert!(
        n.load(std::sync::atomic::Ordering::Relaxed) > 4,
        "the refused bytes were sent"
    );
}

/// Valid XML followed by whitespace forever: only a ceiling on the read ends it, so each of
/// these would hang (and time out) without its cap.
fn endless(status: &str, xml: &str) -> Reply {
    Reply::Endless(raw(status, &[], xml.as_bytes()))
}

async fn finishes<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(20), f)
        .await
        .expect("an unbounded read: the call never finished")
}

#[tokio::test]
async fn bodies_are_bounded() {
    let mut msg = b"<Error><Code>AccessDenied</Code><Message>".to_vec();
    msg.extend_from_slice("é".repeat(10_000).as_bytes());
    msg.extend_from_slice(b"</Message></Error>");
    let c = client(
        provider(vec![
            reply("403 Forbidden", &[], &msg), // long multi-byte message: no panic
            endless("403 Forbidden", "<Error><Code>AccessDenied</Code>"),
            endless(
                "200 OK",
                "<ListVersionsResult><IsTruncated>false</IsTruncated>",
            ),
            endless(
                "200 OK",
                "<Retention><Mode>COMPLIANCE</Mode>\
                 <RetainUntilDate>2027-01-01T00:00:00Z</RetainUntilDate></Retention>",
            ),
            endless("200 OK", "abc"),
        ])
        .await,
    );
    let e = finishes(c.get_bytes("k", "v", 10)).await.unwrap_err();
    assert_eq!(e.code(), Some("AccessDenied"));
    // Error bodies: only a prefix is read, and the code still comes through.
    let e = finishes(c.get_bytes("k", "v", 10)).await.unwrap_err();
    assert_eq!(e.code(), Some("AccessDenied"));
    assert!(finishes(c.list_versions("", 10)).await.is_err());
    assert!(finishes(c.get_retention("k", "v")).await.is_err());
    assert!(finishes(c.get_bytes("k", "v", 1 << 20)).await.is_err());
}

#[tokio::test]
async fn multipart_answers_are_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("big");
    std::fs::write(&src, vec![3u8; 6 << 20]).unwrap();
    let created = "<InitiateMultipartUploadResult><UploadId>u1</UploadId>";
    let c = client(
        provider(vec![
            // Create that never ends.
            endless("200 OK", created),
            // Create, two parts, then a completion that never ends; then the abort.
            sized(
                "200 OK",
                &[],
                format!("{created}</InitiateMultipartUploadResult>").as_bytes(),
            ),
            sized("200 OK", &["etag: \"p1\""], b""),
            sized("200 OK", &["etag: \"p2\""], b""),
            endless("200 OK", "<CompleteMultipartUploadResult><Key>k</Key>"),
            sized("204 No Content", &[], b""),
        ])
        .await,
    )
    .with_multipart(5 << 20, 5 << 20)
    .unwrap();
    use jkbase_s3::StorageClass::Standard;
    assert!(finishes(c.put_file("k", &src, Standard)).await.is_err());
    assert!(finishes(c.put_file("k", &src, Standard)).await.is_err());
}

#[tokio::test]
async fn a_failed_completion_is_retried_only_when_transient() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("big");
    std::fs::write(&src, vec![3u8; 6 << 20]).unwrap();
    let created =
        b"<InitiateMultipartUploadResult><UploadId>u1</UploadId></InitiateMultipartUploadResult>";
    let failed = |code: &str| {
        sized(
            "200 OK",
            &[],
            format!("<Error><Code>{code}</Code></Error>").as_bytes(),
        )
    };
    let c = client(
        provider(vec![
            sized("200 OK", &[], created),
            sized("200 OK", &["etag: \"p1\""], b""),
            sized("200 OK", &["etag: \"p2\""], b""),
            failed("InternalError"),
            sized(
                "200 OK",
                &["x-amz-version-id: v7"],
                b"<CompleteMultipartUploadResult/>",
            ),
            // A permanent failure: not retried, then aborted.
            sized("200 OK", &[], created),
            sized("200 OK", &["etag: \"p1\""], b""),
            sized("200 OK", &["etag: \"p2\""], b""),
            failed("InvalidPart"),
            sized("204 No Content", &[], b""),
        ])
        .await,
    )
    .with_multipart(5 << 20, 5 << 20)
    .unwrap();
    use jkbase_s3::StorageClass::Standard;
    let put = finishes(c.put_file("k", &src, Standard)).await.unwrap();
    assert_eq!(put.version_id, "v7");
    let e = finishes(c.put_file("k", &src, Standard)).await.unwrap_err();
    assert_eq!(e.code(), Some("InvalidPart"));
}

fn page(key: &str, marker: (&str, &str)) -> Reply {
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

/// A download by one of the server's lowest-priority threads: whatever others' commits could wait
/// for is done at normal priority, whether it works out or not.
#[test]
fn a_lowered_threads_download_is_not_written_in_the_idle_class() {
    use jkbase_pace::scratch::{Op, noted};
    let lane = || {
        jkbase_pace::priority::lower_this_thread().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1) // so that the thread asked is the one that wrote
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let good = || reply("200 OK", &[], b"abcd");
            let c = client(provider(vec![good(), good()]).await);
            let dst = dir.path().join("f");
            c.get_to_file("k", "v", &dst, 4).await.unwrap();
            c.get_to_file("k", "v", &dst, 4).await.unwrap_err();
            let mut ops = tokio::task::spawn_blocking(noted).await.unwrap();
            ops.extend(noted());
            for op in [Op::Create, Op::Write, Op::Link, Op::Remove] {
                let n = ops.iter().filter(|(o, _)| *o == op).count();
                assert!(n >= 2, "{op:?}: {ops:?}");
            }
            assert!(ops.iter().all(|(_, idle)| !idle), "{ops:?}");
        });
    };
    std::thread::spawn(lane).join().unwrap();
}

/// Followed, some other page's 200 would be read as a copy deleted or a lock set.
#[tokio::test]
async fn a_redirect_is_no_success() {
    for status in ["301 Moved", "303 See Other", "307 Temporary Redirect"] {
        let to = provider(vec![sized("200 OK", &[], b""), sized("200 OK", &[], b"")]).await;
        let location = format!("location: {to}/elsewhere");
        let away = || sized(status, &[&location], b"");
        let c = client(provider(vec![away(), away()]).await);
        assert!(c.delete_version("k", "v1").await.is_err(), "{status}");
        let until = 2_000_000_000;
        assert!(
            c.extend_retention("k", "v1", until).await.is_err(),
            "{status}"
        );
    }
}
