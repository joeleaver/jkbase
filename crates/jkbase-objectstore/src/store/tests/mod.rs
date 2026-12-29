//! Tests for [`ObjectStore`](super::ObjectStore), split by topic; the helpers shared
//! between topics live here.

use super::*;
use crate::segments::LocalSegments;
use futures_util::TryStreamExt;
use jkbase_pace::ReadLimit;
use md5::{Digest, Md5};
use std::path::PathBuf;
use upload::{MAX_UPLOAD_DEADLINE, MIN_UPLOAD_DEADLINE, MIN_UPLOAD_RATE, upload_deadline};

mod backup;
mod backup_altered;
mod backup_copy;
mod backup_empty_remote;
mod backup_group;
mod backup_lost;
mod backup_send;
mod backup_settle;
mod backup_unreadable;
mod backup_view;
mod backup_view_refusals;
mod backup_waiting;
mod basic;
mod content_hash;
mod copy_check;
mod lifecycle;
mod listing;
mod migration;
mod multipart;
mod priority;
mod ready;
mod restore;
mod snapshot;
mod tier;
mod tier_guards;
mod tier_moves;
mod tier_release;
mod tier_totals;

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
        storage_class: StorageClass::Standard,
        sha256: None,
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

// ---- slow tier ----------------------------------------------------------------

/// Stands in for the server's remote targets: copies by object id, read back as the
/// server's reader would (from the first copy).
#[derive(Default)]
pub(super) struct MemRemote(std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>);

#[async_trait::async_trait]
impl RemoteReader for MemRemote {
    async fn read(
        &self,
        _id: &str,
        placement: &RemotePlacement,
        offset: u64,
        len: u64,
    ) -> std::io::Result<crate::segments::ByteStream> {
        let copies = self.0.lock().unwrap();
        let bytes = copies
            .get(&placement.copies[0].object_id)
            .ok_or_else(|| std::io::Error::other("no such remote object"))?;
        let end = offset
            .checked_add(len)
            .filter(|&e| e <= bytes.len() as u64)
            .ok_or_else(|| std::io::Error::other("short remote object"))?;
        let chunk = bytes::Bytes::copy_from_slice(&bytes[offset as usize..end as usize]);
        Ok(Box::pin(futures_util::stream::iter([Ok(chunk)])))
    }
}

pub(super) const TARGETS: [&str; 2] = ["ovh-us-east", "ovh-us-west"];

pub(super) fn copies_for(id: &str) -> Vec<RemoteCopy> {
    TARGETS
        .iter()
        .map(|t| RemoteCopy {
            target: t.to_string(),
            object_id: format!("{id}-{t}"),
            version_id: format!("v-{id}-{t}"),
            sealed_len: 0,
        })
        .collect()
}

pub(super) fn remote_ref(id: &str, size: u64, written: u64) -> SegRef {
    SegRef {
        id: id.to_string(),
        size,
        remote: Some(RemotePlacement {
            copies: copies_for(id),
            written,
        }),
    }
}

pub(super) async fn put_class(
    s: &ObjectStore,
    bucket: &str,
    key: &str,
    body: &[u8],
    class: StorageClass,
) {
    let opts = PutOptions {
        storage_class: class,
        ..PutOptions::default()
    };
    s.put_object_with(bucket, key, body, opts).await.unwrap();
}

/// Do what the server's mover does for `bucket/key`: read the queued local bytes, record
/// the remote segment pending, "write" its copies to `remote`, swap. One remote segment
/// for the whole object, as a mover may regroup.
pub(super) async fn move_object(
    s: &ObjectStore,
    remote: &MemRemote,
    bucket: &str,
    key: &str,
) -> SwapOutcome {
    let job = s
        .next_to_move(None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.bucket == bucket && j.key == key)
        .expect("queued");
    let mut bytes = Vec::new();
    for seg in &job.segments {
        let chunks: Vec<_> = s
            .move_source(seg)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        bytes.extend(chunks.concat());
    }
    let id = new_segment_id();
    let size = bytes.len() as u64;
    s.add_remote_pending(&id, size, &copies_for(&id))
        .await
        .unwrap();
    for c in copies_for(&id) {
        remote.0.lock().unwrap().insert(c.object_id, bytes.clone());
    }
    let expected: Vec<String> = job.segments.iter().map(|g| g.id.clone()).collect();
    s.swap_to_remote(bucket, key, &expected, &[remote_ref(&id, size, now_secs())])
        .await
        .unwrap()
}

/// The running totals and move queue equal what a full recount derives.
pub(super) fn assert_totals_exact(s: &ObjectStore) {
    let d = s.inner.index.recount_tiers().unwrap();
    assert_eq!(s.inner.index.tier_usage().unwrap(), d.totals);
    assert_eq!(s.inner.index.move_queue().unwrap(), d.queue);
    assert_eq!(s.inner.index.remote_live().unwrap(), d.remote_live);
}
