//! A versioned in-memory S3 over local HTTP, for the senders' tests: every PUT is kept with
//! its bucket and storage class, versions are fetched back by id, and `?versions` listings
//! page as S3's do (by `key-marker` / `version-id-marker`, `page` entries at a time).

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use jkbase_s3::{S3Client, S3Config};
use std::sync::{Arc, Mutex};

pub(crate) struct Put {
    pub(crate) bucket: String,
    pub(crate) key: String,
    pub(crate) version: String,
    pub(crate) class: String,
    pub(crate) body: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct Provider {
    pub(crate) puts: Mutex<Vec<Put>>,
    /// Entries per listing page; 0 is S3's 1000.
    pub(crate) page: std::sync::atomic::AtomicUsize,
    /// Requests answered, by kind.
    pub(crate) heads: std::sync::atomic::AtomicUsize,
    pub(crate) lists: std::sync::atomic::AtomicUsize,
}

impl Provider {
    /// Serve on a fresh local port.
    pub(crate) async fn serve() -> (Arc<Self>, String) {
        let p = Arc::<Self>::default();
        let state = p.clone();
        let app = axum::Router::new()
            .fallback(move |method: Method, uri: Uri, h: HeaderMap, body: Bytes| {
                let p = state.clone();
                async move { p.answer(method, uri, h, body) }
            })
            .layer(axum::extract::DefaultBodyLimit::disable());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (p, format!("http://{addr}"))
    }

    fn answer(
        &self,
        method: Method,
        uri: Uri,
        h: HeaderMap,
        body: Bytes,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        use std::sync::atomic::Ordering::SeqCst;
        let (bucket, key) = uri.path()[1..].split_once('/').unwrap();
        let q = query(uri.query().unwrap_or(""));
        let version = q
            .iter()
            .find(|(k, _)| k == "versionId")
            .map(|(_, v)| v.clone());
        let mut headers = HeaderMap::new();
        let mut puts = self.puts.lock().unwrap();
        if method == Method::GET && key.is_empty() && q.iter().any(|(k, _)| k == "versions") {
            self.lists.fetch_add(1, SeqCst);
            let get = |n: &str| q.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
            let page = match self.page.load(SeqCst) {
                0 => 1000,
                n => n,
            };
            let xml = listing(
                &puts,
                bucket,
                get("prefix").unwrap_or(""),
                get("key-marker"),
                get("version-id-marker"),
                page,
            );
            return (StatusCode::OK, headers, xml.into_bytes());
        }
        if method == Method::HEAD {
            self.heads.fetch_add(1, SeqCst);
        }
        if method == Method::PUT {
            let v = format!("v{}", puts.len() + 1);
            headers.insert("x-amz-version-id", v.parse().unwrap());
            puts.push(Put {
                bucket: bucket.into(),
                key: key.into(),
                version: v,
                class: h["x-amz-storage-class"].to_str().unwrap().into(),
                body: body.to_vec(),
            });
            return (StatusCode::OK, headers, Vec::new());
        }
        let found = puts
            .iter()
            .find(|p| p.bucket == bucket && p.key == key && Some(&p.version) == version.as_ref());
        let Some(found) = found else {
            return (StatusCode::NOT_FOUND, headers, Vec::new());
        };
        headers.insert("x-amz-version-id", found.version.parse().unwrap());
        headers.insert(
            "last-modified",
            "Wed, 16 Dec 2026 00:00:00 GMT".parse().unwrap(),
        );
        if method == Method::HEAD {
            headers.insert("content-length", found.body.len().into());
            return (StatusCode::OK, headers, Vec::new());
        }
        (StatusCode::OK, headers, found.body.clone())
    }
}

fn query(q: &str) -> Vec<(String, String)> {
    let decode = |s: &str| {
        let b = s.as_bytes();
        let (mut out, mut i) = (Vec::new(), 0);
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                let h = std::str::from_utf8(&b[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(h, 16).unwrap());
                i += 3;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    };
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (decode(k), decode(v))
        })
        .collect()
}

/// One page of `bucket`'s versions under `prefix` after the markers: keys in order, a key's
/// versions newest first.
fn listing(
    puts: &[Put],
    bucket: &str,
    prefix: &str,
    key_marker: Option<&str>,
    version_marker: Option<&str>,
    page: usize,
) -> String {
    let mut all: Vec<&Put> = puts
        .iter()
        .filter(|p| p.bucket == bucket && p.key.starts_with(prefix))
        .collect();
    all.sort_by(|a, b| {
        a.key
            .cmp(&b.key)
            .then(b.version.len().cmp(&a.version.len()))
            .then(b.version.cmp(&a.version))
    });
    let start = match (key_marker, version_marker) {
        (None, _) => 0,
        (Some(k), None) => all.partition_point(|p| p.key.as_str() <= k),
        (Some(k), Some(v)) => all
            .iter()
            .position(|p| p.key == k && p.version == v)
            .map_or(all.len(), |i| i + 1),
    };
    let rest = &all[start.min(all.len())..];
    let shown = &rest[..rest.len().min(page)];
    let mut xml = String::from("<ListVersionsResult>");
    match shown.last().filter(|_| rest.len() > page) {
        Some(last) => xml.push_str(&format!(
            "<IsTruncated>true</IsTruncated><NextKeyMarker>{}</NextKeyMarker>\
             <NextVersionIdMarker>{}</NextVersionIdMarker>",
            last.key, last.version
        )),
        None => xml.push_str("<IsTruncated>false</IsTruncated>"),
    }
    for p in shown {
        xml.push_str(&format!(
            "<Version><Key>{}</Key><VersionId>{}</VersionId><IsLatest>false</IsLatest>\
             <LastModified>2026-12-16T00:00:00Z</LastModified><Size>{}</Size></Version>",
            p.key,
            p.version,
            p.body.len()
        ));
    }
    xml.push_str("</ListVersionsResult>");
    xml
}

pub(crate) fn client(endpoint: &str, bucket: &str) -> S3Client {
    S3Client::new(S3Config {
        endpoint: endpoint.into(),
        region: "r".into(),
        bucket: bucket.into(),
        access_key: "AK".into(),
        secret_key: "SK".into(),
        allow_http: true,
        forbid_host: None,
    })
    .unwrap()
}
