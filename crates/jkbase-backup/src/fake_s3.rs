//! A versioned in-memory S3 over local HTTP, for the senders' tests: every PUT is kept with
//! its bucket and storage class, and versions are fetched back by id.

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
        let (bucket, key) = uri.path()[1..].split_once('/').unwrap();
        let version = uri
            .query()
            .and_then(|q| q.strip_prefix("versionId="))
            .map(str::to_string);
        let mut headers = HeaderMap::new();
        let mut puts = self.puts.lock().unwrap();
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
