//! `versions_of` against a small versioned listing over local HTTP, paged three entries at a
//! time: it finds exactly the versions of the keys asked for, seeks past what it doesn't
//! need, and follows a key whose versions straddle a page.

use jkbase_s3::{S3Client, S3Config, VersionKind};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// Entries per page the listing answers with.
const PAGE: usize = 3;

type Bucket = BTreeMap<String, Vec<(String, u64)>>;

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            out.push(
                u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16).unwrap(),
            );
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// One page after `(key-marker, version-id-marker)`, as S3 pages a versioned listing.
fn page(bucket: &Bucket, prefix: &str, km: Option<&str>, vm: Option<&str>) -> String {
    let mut all = Vec::new();
    for (k, versions) in bucket.range(prefix.to_string()..) {
        if !k.starts_with(prefix) {
            break;
        }
        for (v, size) in versions {
            all.push((k.clone(), v.clone(), *size));
        }
    }
    let start = match (km, vm) {
        (None, _) => 0,
        (Some(k), None) => all.partition_point(|(key, _, _)| key.as_str() <= k),
        (Some(k), Some(v)) => {
            all.iter()
                .position(|(key, ver, _)| key == k && ver == v)
                .expect("a version marker the listing gave")
                + 1
        }
    };
    let rest = &all[start..];
    let shown = &rest[..rest.len().min(PAGE)];
    let mut xml = String::from("<ListVersionsResult>");
    if rest.len() > PAGE {
        let (k, v, _) = &shown[PAGE - 1];
        xml.push_str(&format!(
            "<IsTruncated>true</IsTruncated><NextKeyMarker>{k}</NextKeyMarker>\
             <NextVersionIdMarker>{v}</NextVersionIdMarker>"
        ));
    } else {
        xml.push_str("<IsTruncated>false</IsTruncated>");
    }
    for (k, v, size) in shown {
        xml.push_str(&format!(
            "<Version><Key>{k}</Key><VersionId>{v}</VersionId><IsLatest>true</IsLatest>\
             <LastModified>2026-12-17T10:00:00Z</LastModified><Size>{size}</Size></Version>"
        ));
    }
    xml.push_str("</ListVersionsResult>");
    xml
}

/// Serve `bucket`'s listing; every request's `key-marker` is kept in `seen`.
async fn serve(bucket: Bucket, seen: Arc<Mutex<Vec<Option<String>>>>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let bucket = Arc::new(bucket);
    tokio::spawn(async move {
        loop {
            let (s, _) = l.accept().await.unwrap();
            let (bucket, seen) = (bucket.clone(), seen.clone());
            tokio::spawn(async move {
                let mut s = BufReader::new(s);
                loop {
                    let mut line = String::new();
                    if s.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    loop {
                        let mut h = String::new();
                        s.read_line(&mut h).await.unwrap();
                        if h == "\r\n" {
                            break;
                        }
                    }
                    let target = line.split(' ').nth(1).unwrap();
                    let query = target.split_once('?').map_or("", |(_, q)| q);
                    let q: BTreeMap<String, String> = query
                        .split('&')
                        .filter(|p| !p.is_empty())
                        .map(|p| {
                            let (k, v) = p.split_once('=').unwrap_or((p, ""));
                            (decode(k), decode(v))
                        })
                        .collect();
                    let km = q.get("key-marker").map(String::as_str);
                    seen.lock().unwrap().push(km.map(str::to_string));
                    let body = page(
                        &bucket,
                        &q["prefix"],
                        km,
                        q.get("version-id-marker").map(String::as_str),
                    );
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/xml\r\n\
                         content-length: {}\r\n\r\n",
                        body.len()
                    );
                    let w = s.get_mut();
                    w.write_all(head.as_bytes()).await.unwrap();
                    w.write_all(body.as_bytes()).await.unwrap();
                }
            });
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

fn name(i: usize) -> String {
    format!("o/{i:04x}")
}

#[tokio::test]
async fn finds_exactly_the_versions_asked_for() {
    let mut bucket = Bucket::new();
    for i in 0..60 {
        bucket.insert(name(i), vec![(format!("v{i}"), i as u64)]);
    }
    // Key 21 has four versions: they straddle a page wherever it starts.
    bucket.insert(name(21), (0..4).map(|v| (format!("v21.{v}"), 21)).collect());
    bucket.insert("p/other".into(), vec![("vx".into(), 1)]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s3 = client(serve(bucket, seen.clone()).await);

    // Sparse: two far-apart keys, one missing from the bucket, and the straddling one.
    let want = vec![name(3), name(21), name(40), name(100)];
    let got = s3.versions_of("o/", &want).await.unwrap();
    let mut pairs: Vec<(String, String)> = got
        .iter()
        .map(|v| (v.key.clone(), v.version_id.clone()))
        .collect();
    pairs.sort();
    let mut expect = vec![(name(3), "v3".to_string()), (name(40), "v40".to_string())];
    expect.extend((0..4).map(|v| (name(21), format!("v21.{v}"))));
    expect.sort();
    assert_eq!(pairs, expect);
    assert!(got.iter().all(|v| v.kind == VersionKind::Object));
    // It sought: far fewer requests than the 23 pages a full walk takes.
    let n = seen.lock().unwrap().len();
    assert!(n <= 7, "{n} requests");
    assert_eq!(
        seen.lock().unwrap()[0].as_deref(),
        Some("o/0002"),
        "the first seek lands just below the first key"
    );

    // Dense: every key, in about as many requests as pages.
    seen.lock().unwrap().clear();
    let all: Vec<String> = (0..60).map(name).collect();
    let got = s3.versions_of("o/", &all).await.unwrap();
    assert_eq!(got.len(), 63);
    let n = seen.lock().unwrap().len();
    assert!(n <= 63 / PAGE + 2, "{n} requests");

    assert!(s3.versions_of("o/", &[]).await.unwrap().is_empty());
    assert!(
        s3.versions_of("o/", &[name(2), name(1)]).await.is_err(),
        "unsorted"
    );
    assert!(s3.versions_of("o/", &["p/other".into()]).await.is_err());
}
