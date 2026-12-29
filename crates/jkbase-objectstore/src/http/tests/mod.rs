//! HTTP-level tests of the S3 router, split by topic; shared helpers live here.

use super::*;
use axum::body::to_bytes;
use axum::http::Request;
use md5::{Digest, Md5};
use std::sync::atomic::{AtomicU64, Ordering};
use tower::ServiceExt; // oneshot

static TMP: AtomicU64 = AtomicU64::new(0);

pub(super) fn store() -> (Arc<ObjectStore>, std::path::PathBuf) {
    // The pid keeps concurrent test runs on one machine out of each other's roots.
    let dir = std::env::temp_dir().join(format!(
        "jkb-objhttp-{}-{}",
        std::process::id(),
        TMP.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    (Arc::new(ObjectStore::open(&dir).unwrap()), dir)
}

pub(super) async fn body_str(resp: Response) -> (StatusCode, HeaderMap, String) {
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

pub(super) fn between(s: &str, start: &str, end: &str) -> String {
    let i = s.find(start).unwrap() + start.len();
    let j = s[i..].find(end).unwrap();
    s[i..i + j].to_string()
}

mod copy;
mod create_only;
mod framed;
mod listing;
mod multipart;
mod objects;
mod params;
mod storage_class;
