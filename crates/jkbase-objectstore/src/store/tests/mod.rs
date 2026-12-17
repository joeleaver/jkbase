//! Tests for [`ObjectStore`](super::ObjectStore), split by topic; the helpers shared
//! between topics live here.

use super::*;
use crate::segments::LocalSegments;
use futures_util::TryStreamExt;
use md5::{Digest, Md5};
use std::path::PathBuf;
use upload::{MAX_UPLOAD_DEADLINE, MIN_UPLOAD_DEADLINE, MIN_UPLOAD_RATE, upload_deadline};

mod basic;
mod lifecycle;
mod listing;
mod migration;
mod multipart;

pub(super) fn root(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("jkb-obj-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A part exactly at S3's minimum for all but the last part.
pub(super) fn big(fill: u8) -> Vec<u8> {
    vec![fill; crate::index::MIN_PART_SIZE as usize]
}

pub(super) async fn read_all(body: ObjectBody) -> Vec<u8> {
    let chunks: Vec<_> = body.into_stream().try_collect().await.unwrap();
    chunks.concat()
}

/// A key of exactly `n` bytes with a recognisable shape.
pub(super) fn key_of(n: usize, tag: &str) -> String {
    let mut k = format!("bundle-inputs/{tag}/");
    while k.len() < n {
        k.push('x');
    }
    k.truncate(n);
    k
}

/// Claim (and return, sorted) every segment the sweeper would reclaim now.
pub(super) fn due(s: &ObjectStore) -> Vec<String> {
    let mut v = s.inner.index.claim_due(now_secs(), usize::MAX).unwrap();
    v.sort();
    v
}

pub(super) fn row(s: &ObjectStore, bucket: &str, key: &str) -> ObjectRow {
    s.inner.index.get_object(bucket, key).unwrap()
}

/// Segment files on disk (excluding in-progress temp files).
pub(super) fn segment_files(dir: &Path) -> usize {
    let mut n = 0;
    for fan in std::fs::read_dir(dir.join(SEGMENTS_DIR)).unwrap() {
        let fan = fan.unwrap();
        if fan.file_name() != ".tmp" {
            n += std::fs::read_dir(fan.path()).unwrap().count();
        }
    }
    n
}

pub(super) fn local(dir: &Path) -> LocalSegments {
    LocalSegments::open(dir.join(SEGMENTS_DIR)).unwrap()
}

pub(super) fn legacy_object(dir: &Path, bucket: &str, key: &str, body: &[u8]) {
    let b = dir.join(bucket);
    std::fs::create_dir_all(&b).unwrap();
    let stem = crate::legacy::object_stem(key);
    std::fs::write(b.join(&stem), body).unwrap();
    let meta = ObjectMeta {
        key: key.to_string(),
        size: body.len() as u64,
        etag: hex(&Md5::digest(body)),
        content_type: "text/plain".into(),
        last_modified: 1,
        cache_control: Some("max-age=60".into()),
    };
    std::fs::write(
        b.join(format!("{stem}.meta")),
        serde_json::to_vec(&meta).unwrap(),
    )
    .unwrap();
}

pub(super) fn root_entries(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}
