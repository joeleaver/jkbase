//! The off-host backup state every live-row change keeps: the queue, the sent rows, the
//! outbox and their counters; the layout-4 migration. The sender's own steps, and races
//! against them, are in `backup_send`.

use super::*;

/// What a sender would record for `seg` sent as file `f-<seg>`.
pub(super) fn sent_for(seg: &SegRef) -> SentSegment {
    SentSegment {
        file_id: format!("f-{}", seg.id),
        version_id: format!("v-{}", seg.id),
        sealed_size: seg.size + 40,
        sealed_sha256: "00".repeat(32),
        inner_size: seg.size + 8,
        encoding: "none".into(),
        data_size: seg.size,
        data_sha256: "11".repeat(32),
        list: None,
    }
}

/// Upload every segment of `job` not yet uploaded, reading it as the sender would.
pub(super) async fn upload(s: &ObjectStore, job: &BackupJob) {
    for seg in job
        .segments
        .iter()
        .filter(|g| !job.uploaded.contains(&g.id))
    {
        let sent = sent_for(seg);
        s.begin_segment_send(job, &seg.id, &sent.file_id)
            .await
            .unwrap();
        let chunks: Vec<_> = s
            .local_source(seg)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(chunks.concat().len() as u64, seg.size);
        s.finish_segment_send(&seg.id, &sent).await.unwrap();
    }
}

/// The queued job for `bucket/key`.
pub(super) async fn job(s: &ObjectStore, bucket: &str, key: &str) -> BackupJob {
    queued(s)
        .await
        .into_iter()
        .find(|j| j.bucket == bucket && j.key == key)
        .expect("queued")
}

pub(super) async fn queued(s: &ObjectStore) -> Vec<BackupJob> {
    s.next_backup_batch(usize::MAX).await.unwrap()
}

/// Send `bucket/key`'s queued version end to end.
pub(super) async fn send(s: &ObjectStore, bucket: &str, key: &str) -> MarkOutcome {
    let j = job(s, bucket, key).await;
    upload(s, &j).await;
    s.mark_sent(&j).await.unwrap()
}

/// The running backup state equals a full recount.
pub(super) fn assert_backup_exact(s: &ObjectStore) {
    let (want, have) = s.inner.index.backup_recount().unwrap();
    assert_eq!(have, want);
    let (bytes, files) = s.inner.index.backup_named().unwrap();
    assert_eq!((bytes, files), (want.named_bytes, want.named_files));
}

pub(super) fn sent_change(s: &ObjectStore, bucket: &str, key: &str) -> Option<u64> {
    s.inner.index.sent_change(bucket, key).unwrap()
}

/// Outbox rows, all of them.
pub(super) async fn outbox(s: &ObjectStore) -> Vec<(String, UnnamedSegment)> {
    s.drain_unnamed(usize::MAX).await.unwrap()
}

/// A standard write queues, a send names it and dequeues; an overwrite queues again while
/// the old version stays named, and naming the new one sends the old one's file to the
/// outbox with its version count. Slow-class objects are never queued.
#[tokio::test]
async fn sending_names_a_version_and_an_overwrite_waits_its_turn() {
    let dir = root("bk-basic");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "a", &b"one"[..], "text/plain", None)
        .await
        .unwrap();
    put_class(&s, "bkt", "slow", b"cold", StorageClass::StandardIa).await;
    let q = queued(&s).await;
    assert_eq!(q.len(), 1, "only the standard object: {q:?}");
    assert!(q[0].uploaded.is_empty());
    assert_backup_exact(&s);

    let first = q[0].clone();
    assert_eq!(send(&s, "bkt", "a").await, MarkOutcome::Named);
    assert!(queued(&s).await.is_empty());
    assert_eq!(sent_change(&s, "bkt", "a"), Some(first.change));
    assert_eq!(s.backup_named().await.unwrap(), (3 + 40, 1));
    assert_eq!(
        s.mark_sent(&first).await.unwrap(),
        MarkOutcome::AlreadyNamed
    );
    assert_backup_exact(&s);

    s.put_object("bkt", "a", &b"two!"[..], "text/plain", None)
        .await
        .unwrap();
    let second = job(&s, "bkt", "a").await;
    assert!(second.change > first.change);
    assert_eq!(
        sent_change(&s, "bkt", "a"),
        Some(first.change),
        "old stays named"
    );
    assert!(outbox(&s).await.is_empty());
    assert_backup_exact(&s);

    assert_eq!(send(&s, "bkt", "a").await, MarkOutcome::Named);
    assert_eq!(s.backup_named().await.unwrap(), (4 + 40, 1));
    let out = outbox(&s).await;
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, first.segments[0].id);
    assert_eq!((out[0].1.sealed_bytes, out[0].1.files), (3 + 40, 1));
    assert_backup_exact(&s);

    s.forget_unnamed(&[out[0].0.clone()]).await.unwrap();
    assert!(outbox(&s).await.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A multipart version is one file per segment, counted once as a version.
#[tokio::test]
async fn a_multipart_version_counts_once() {
    let dir = root("bk-multipart");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let up = s
        .create_multipart("bkt", "mp", "application/octet-stream", None)
        .await
        .unwrap();
    s.upload_part("bkt", &up, 1, &big(1)[..], None)
        .await
        .unwrap();
    s.upload_part("bkt", &up, 2, &b"tail"[..], None)
        .await
        .unwrap();
    s.complete_multipart("bkt", "mp", &up, &[1, 2])
        .await
        .unwrap();
    assert_eq!(job(&s, "bkt", "mp").await.segments.len(), 2);
    assert_eq!(send(&s, "bkt", "mp").await, MarkOutcome::Named);
    let size = crate::index::MIN_PART_SIZE + 4;
    assert_eq!(s.backup_named().await.unwrap(), (size + 80, 1));
    s.delete_object("bkt", "mp").await.unwrap();
    let out = outbox(&s).await;
    assert_eq!(out.iter().map(|(_, u)| u.files).sum::<u64>(), 1);
    assert_eq!(
        out.iter().map(|(_, u)| u.sealed_bytes).sum::<u64>(),
        size + 80
    );
    assert_eq!(s.backup_named().await.unwrap(), (0, 0));
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sent standard version stays named while a slow-class overwrite waits locally (the
/// slow tier is that one's off-host copy); the swap unnames it. A restore brings the local
/// bytes back without queueing them, and a later standard write queues again.
#[tokio::test]
async fn a_swap_to_remote_unnames_and_restore_local_stays_unqueued() {
    let dir = root("bk-swap");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "k", &b"standard"[..], "text/plain", None)
        .await
        .unwrap();
    let first = job(&s, "bkt", "k").await;
    assert_eq!(send(&s, "bkt", "k").await, MarkOutcome::Named);

    put_class(&s, "bkt", "k", b"slow bytes", StorageClass::StandardIa).await;
    assert!(queued(&s).await.is_empty(), "slow-class is never sent");
    assert_eq!(sent_change(&s, "bkt", "k"), Some(first.change));
    assert_backup_exact(&s);

    assert_eq!(
        move_object(&s, &remote, "bkt", "k").await,
        SwapOutcome::Swapped
    );
    assert_eq!(sent_change(&s, "bkt", "k"), None, "the swap unnamed it");
    assert_eq!(s.backup_named().await.unwrap(), (0, 0));
    let out = outbox(&s).await;
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, first.segments[0].id);
    assert!(queued(&s).await.is_empty());
    assert_backup_exact(&s);

    let remote_id = row(&s, "bkt", "k").segments[0].id.clone();
    assert_eq!(
        s.restore_local(&remote_id).await.unwrap(),
        RestoreOutcome::Restored
    );
    assert!(row(&s, "bkt", "k").segments[0].remote.is_none());
    assert!(
        queued(&s).await.is_empty(),
        "restored slow bytes are not sent"
    );
    assert_eq!(sent_change(&s, "bkt", "k"), None);
    assert_backup_exact(&s);

    s.put_object("bkt", "k", &b"standard again"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(send(&s, "bkt", "k").await, MarkOutcome::Named);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The first open of a layout-3 index numbers every live key and queues exactly its local
/// standard objects (not slow-class ones, local or remote), and stamps layout 4.
#[tokio::test]
async fn opening_a_layout_3_index_queues_every_local_standard_object() {
    let dir = root("bk-layout");
    let remote = MemRemote::default();
    {
        let s = ObjectStore::open(&dir).unwrap();
        s.create_bucket("bkt").await.unwrap();
        s.create_bucket("bkt2").await.unwrap();
        for (b, k) in [("bkt", "a"), ("bkt", "b"), ("bkt2", "a")] {
            s.put_object(b, k, k.as_bytes(), "text/plain", None)
                .await
                .unwrap();
        }
        put_class(&s, "bkt", "slow-local", b"s", StorageClass::StandardIa).await;
        put_class(&s, "bkt", "slow-remote", b"r", StorageClass::StandardIa).await;
        move_object(&s, &remote, "bkt", "slow-remote").await;
        s.inner.index.forget_backup_state().unwrap();
        s.inner.index.set_layout(crate::index::LAYOUT_V3).unwrap();
    }
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.inner.index.layout().unwrap(), crate::index::LAYOUT_V4);
    let mut names: Vec<_> = queued(&s)
        .await
        .into_iter()
        .map(|j| format!("{}/{}", j.bucket, j.key))
        .collect();
    names.sort();
    assert_eq!(names, ["bkt/a", "bkt/b", "bkt2/a"]);
    let (want, _) = s.inner.index.backup_recount().unwrap();
    assert_eq!(want.keys.len(), 5, "every live key numbered");
    assert_backup_exact(&s);

    // Reopening a layout-4 index changes nothing.
    let before = s.inner.index.dump_tables().unwrap();
    drop(s);
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.inner.index.dump_tables().unwrap(), before);
    assert_eq!(send(&s, "bkt", "a").await, MarkOutcome::Named);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Layout-1 objects arrive through the migration's commits, which queue them.
#[tokio::test]
async fn a_layout_1_migration_queues_its_objects() {
    let dir = root("bk-legacy");
    legacy_object(&dir, "bkt", "old", b"legacy bytes");
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.inner.index.layout().unwrap(), crate::index::LAYOUT);
    let q = queued(&s).await;
    assert_eq!(q.len(), 1);
    assert_eq!((q[0].bucket.as_str(), q[0].key.as_str()), ("bkt", "old"));
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}
