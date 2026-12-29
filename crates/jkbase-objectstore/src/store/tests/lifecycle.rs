use super::*;

/// A GET keeps reading the version it looked up after an overwrite or delete: its
/// segments are pinned for as long as the body (or its stream) lives, then reclaimed
/// by the next sweep.
#[tokio::test]
async fn readers_pin_their_version_until_dropped() {
    let dir = root("pins");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "k", &b"old"[..], "t", None)
        .await
        .unwrap();
    let old_seg = row(&s, "bkt", "k").segments[0].id.clone();
    let (_, before) = s.get_object("bkt", "k").await.unwrap();
    let stream = before.into_stream(); // the stream, not just the body, holds the pin
    s.put_object("bkt", "k", &b"new!"[..], "t", None)
        .await
        .unwrap();
    assert!(
        local(&dir).exists(&old_seg),
        "pinned segment survived the overwrite"
    );
    assert_eq!(s.collect_garbage().await.unwrap(), 0, "and the sweep");
    let chunks: Vec<_> = stream.try_collect().await.unwrap();
    assert_eq!(chunks.concat(), b"old");
    assert_eq!(
        read_all(s.get_object("bkt", "k").await.unwrap().1).await,
        b"new!"
    );
    // Stream consumed and dropped: the pin is released and the sweep reclaims it.
    assert_eq!(s.collect_garbage().await.unwrap(), 1);
    assert!(!local(&dir).exists(&old_seg));
    assert_eq!(segment_files(&dir), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A write whose process died between "pending" and its commit is reclaimed once it
/// is past the orphan age, and never before; a commit whose pending row was claimed
/// meanwhile (a live writer the clock made look dead) is refused.
#[tokio::test]
async fn crashed_writes_are_reclaimed_after_the_orphan_age() {
    let dir = root("orphan");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let now = now_secs();
    let (fresh, dead) = (new_id(), new_id());
    s.inner
        .index
        .add_pending(std::slice::from_ref(&fresh), now)
        .unwrap();
    s.inner
        .index
        .add_pending(
            std::slice::from_ref(&dead),
            now - crate::index::PENDING_ORPHAN_AGE - 1,
        )
        .unwrap();
    for id in [&fresh, &dead] {
        let mut w = s.inner.segments.create(id).await.unwrap();
        w.write(b"bytes").await.unwrap();
        w.commit().await.unwrap();
    }
    assert_eq!(s.collect_garbage().await.unwrap(), 1);
    assert!(!local(&dir).exists(&dead) && local(&dir).exists(&fresh));

    let r = ObjectRow {
        meta: ObjectMeta {
            key: "k".into(),
            size: 5,
            etag: "e".into(),
            content_type: "t".into(),
            last_modified: now,
            cache_control: None,
            storage_class: StorageClass::Standard,
            sha256: None,
        },
        segments: vec![SegRef::local(dead, 5)],
    };
    assert!(s.inner.index.commit_object("bkt", &r, now).is_err());
    assert!(matches!(
        s.head_object("bkt", "k").await,
        Err(ObjectError::NoSuchKey(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A failed write (bad checksum) leaves nothing behind: no pending row, no garbage,
/// no bytes.
#[tokio::test]
async fn failed_writes_release_their_segment() {
    let dir = root("failed-write");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    assert!(matches!(
        s.put_object("bkt", "k", &b"body"[..], "t", Some(&"0".repeat(64)))
            .await,
        Err(ObjectError::ContentSha256Mismatch)
    ));
    assert_eq!(segment_files(&dir), 0);
    assert_eq!(s.collect_garbage().await.unwrap(), 0, "released at once");
    assert!(due(&s).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A PUT cancelled mid-body (client gone) releases and deletes its segment instead of
/// leaving it for the 12 h orphan sweep.
#[tokio::test]
async fn a_cancelled_write_releases_its_segment() {
    let dir = root("cancelled");
    let s = Arc::new(ObjectStore::open(&dir).unwrap());
    s.create_bucket("bkt").await.unwrap();
    let (mut tx, rx) = tokio::io::duplex(64);
    let task = {
        let s = s.clone();
        tokio::spawn(async move { s.put_object("bkt", "k", rx, "t", None).await })
    };
    tokio::io::AsyncWriteExt::write_all(&mut tx, b"partial")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    task.abort();
    let _ = task.await;
    // The release runs in a task the drop spawns, so wait for it to finish rather
    // than for a fixed time a loaded CI runner can exceed. Wait on the index rows as
    // well as the file: the pending row is recorded before the file is created, and
    // the garbage row is forgotten only after the file is deleted, so "no file" alone
    // can hold before the release has finished. The deadline only bounds a real failure.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while (s.inner.index.unreleased_count().unwrap() != 0 || segment_files(&dir) != 0)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Neither left pending (a claim far in the future would retire it) nor garbage.
    let later = now_secs() + crate::index::PENDING_ORPHAN_AGE + 1;
    let left = s.inner.index.claim_due(later, usize::MAX).unwrap();
    assert!(
        left.is_empty(),
        "released and deleted, not left for the sweeper: {left:?}"
    );
    assert_eq!(segment_files(&dir), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression (re-review BLOCKER): a request cancelled while its commit transaction is
/// on the blocking pool lets the commit land AND drops its PendingSegment, whose
/// release must then do nothing — it used to put the now-referenced id into garbage,
/// and the sweeper deleted a committed object's bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_cancelled_mid_commit_keeps_its_bytes() {
    let dir = root("cancel-commit");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let mut body: &[u8] = b"precious bytes";
    let (pending, written) = s.write_segment(&mut body, None, None).await.unwrap();
    let size = written.size;
    let id = pending.id().to_string();
    let row = ObjectRow {
        meta: ObjectMeta {
            key: "k".into(),
            size,
            etag: hex(&written.md5),
            content_type: "t".into(),
            last_modified: now_secs(),
            cache_control: None,
            storage_class: StorageClass::Standard,
            sha256: None,
        },
        segments: vec![SegRef::local(id.clone(), size)],
    };
    // Same closure put_object_capped passes; the sleep stands in for a slow fsync.
    let fut = s.commit_with(pending, move |ix| {
        // Committed; the request is cancelled before the blocking task's result is
        // polled (equivalently: cancelled while redb's fsync holds the write lock, so
        // the Drop's discard queues behind it).
        let retired = ix.commit_object("bkt", &row, now_secs())?;
        std::thread::sleep(Duration::from_millis(300));
        Ok(((), retired))
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), fut)
            .await
            .is_err()
    );
    tokio::time::sleep(Duration::from_millis(700)).await;
    // The row committed.
    s.head_object("bkt", "k").await.unwrap();
    // ...and its only segment is now garbage.
    let due = s.inner.index.claim_due(now_secs(), usize::MAX).unwrap();
    assert!(!due.contains(&id), "a referenced segment is never garbage");
    assert_eq!(s.collect_garbage().await.unwrap(), 0);
    let got = match s.get_object("bkt", "k").await {
        Ok((_, b)) => b
            .into_stream()
            .try_collect::<Vec<_>>()
            .await
            .map(|c| c.concat()),
        Err(e) => Err(std::io::Error::other(e.to_string())),
    };
    assert_eq!(
        got.as_deref().ok(),
        Some(&b"precious bytes"[..]),
        "GET after sweep: {got:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// PUTs abandoned by their client at arbitrary points (a timeout drops the request
/// future). Every object that nevertheless committed stays readable after a sweep.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abandoned_puts_never_lose_committed_objects() {
    let dir = root("abandon");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let body = vec![7u8; 64 * 1024];
    for i in 0..100u64 {
        let key = format!("k{i}");
        let us = 200 + i * 61;
        let _ = tokio::time::timeout(
            Duration::from_micros(us),
            s.put_object("bkt", &key, &body[..], "t", None),
        )
        .await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    s.collect_garbage().await.unwrap();
    let (mut ok, mut lost) = (0, 0);
    for i in 0..100u64 {
        if let Ok((_, b)) = s.get_object("bkt", &format!("k{i}")).await {
            match b.into_stream().try_collect::<Vec<_>>().await {
                Ok(_) => ok += 1,
                Err(_) => lost += 1,
            }
        }
    }
    eprintln!("committed+readable {ok}, committed but bytes deleted {lost}");
    assert_eq!(lost, 0);
    let _ = std::fs::remove_dir_all(&dir);
}
