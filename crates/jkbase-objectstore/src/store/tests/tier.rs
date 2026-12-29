//! Storage class, the move queue, rows from before the slow tier, and reads and deletes
//! of remote objects.

use super::*;
use std::sync::Mutex;

/// Rows written before the slow tier read back unchanged, and standard/local rows written
/// now are byte-identical to them.
#[test]
fn old_rows_read_back_unchanged() {
    let meta: ObjectMeta = serde_json::from_str(
        r#"{"key":"k","size":1,"etag":"e","content_type":"t","last_modified":1}"#,
    )
    .unwrap();
    assert_eq!(meta.storage_class, StorageClass::Standard);
    assert!(
        !serde_json::to_string(&meta)
            .unwrap()
            .contains("storage_class")
    );
    let ia = ObjectMeta {
        storage_class: StorageClass::StandardIa,
        ..meta
    };
    let json = serde_json::to_string(&ia).unwrap();
    assert!(json.contains(r#""storage_class":"STANDARD_IA""#), "{json}");
    assert_eq!(serde_json::from_str::<ObjectMeta>(&json).unwrap(), ia);

    let seg: SegRef = serde_json::from_str(r#"{"id":"ab","size":3}"#).unwrap();
    assert_eq!(seg, SegRef::local("ab", 3));
    assert_eq!(
        serde_json::to_string(&seg).unwrap(),
        r#"{"id":"ab","size":3}"#
    );
    let remote = remote_ref("ab", 3, 7);
    let back: SegRef = serde_json::from_str(&serde_json::to_string(&remote).unwrap()).unwrap();
    assert_eq!(back, remote);

    let up: UploadInfo =
        serde_json::from_str(r#"{"key":"k","content_type":"t","initiated":1}"#).unwrap();
    assert_eq!(up.storage_class, StorageClass::Standard);
}

/// A slow-class object is queued in the commit that makes it visible, and dequeued by an
/// overwrite to standard or a delete; standard objects never are. Multipart takes the
/// class from its initiate.
#[tokio::test]
async fn slow_objects_are_queued_for_the_mover() {
    let dir = root("tier-queue");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "cold", b"12345", StorageClass::StandardIa).await;
    put_class(&s, "bkt", "warm", b"123", StorageClass::Standard).await;
    assert_eq!(
        s.head_object("bkt", "cold").await.unwrap().storage_class,
        StorageClass::StandardIa
    );
    let jobs = s.next_to_move(None, 10).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        (jobs[0].bucket.as_str(), jobs[0].key.as_str()),
        ("bkt", "cold")
    );
    assert_eq!(jobs[0].segments, row(&s, "bkt", "cold").segments);
    assert_eq!(
        s.tier_usage().await.unwrap(),
        TierUsage {
            local_bytes: 8,
            slow_bytes: 0,
            slow_pending_bytes: 5,
            slow_objects: 1,
            slow_pending_objects: 1,
        }
    );

    let uid = s
        .create_multipart_with("bkt", "mp", "t", None, StorageClass::StandardIa)
        .await
        .unwrap();
    s.upload_part("bkt", &uid, 1, &b"part"[..], None)
        .await
        .unwrap();
    s.complete_multipart("bkt", "mp", &uid, &[1]).await.unwrap();
    assert_eq!(
        s.head_object("bkt", "mp").await.unwrap().storage_class,
        StorageClass::StandardIa
    );
    let keys = |jobs: Vec<MoveJob>| jobs.into_iter().map(|j| j.key).collect::<Vec<_>>();
    assert_eq!(
        keys(s.next_to_move(None, 10).await.unwrap()),
        ["cold", "mp"]
    );
    // The cursor resumes after a job the mover keeps failing.
    assert_eq!(
        keys(s.next_to_move(Some(("bkt", "cold")), 10).await.unwrap()),
        ["mp"]
    );

    s.put_object("bkt", "cold", &b"now standard"[..], "t", None)
        .await
        .unwrap();
    s.delete_object("bkt", "mp").await.unwrap();
    assert!(s.next_to_move(None, 10).await.unwrap().is_empty());
    assert_eq!(
        s.tier_usage().await.unwrap(),
        TierUsage {
            local_bytes: 15,
            ..TierUsage::default()
        }
    );
    assert_totals_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A moved object reads from the remote reader, whole and by range; without a reader
/// installed the GET is refused up front with a clear error, never a panic or a 200 that
/// breaks mid-body.
#[tokio::test]
async fn moved_objects_read_through_the_remote_reader() {
    let dir = root("tier-read");
    let remote = Arc::new(MemRemote::default());
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(
        &s,
        "bkt",
        "k",
        b"hello slow world",
        StorageClass::StandardIa,
    )
    .await;
    assert_eq!(
        move_object(&s, &remote, "bkt", "k").await,
        SwapOutcome::Swapped
    );
    assert!(matches!(
        s.get_object("bkt", "k").await,
        Err(ObjectError::SlowTierUnavailable)
    ));

    let opts = OpenOptions {
        remote_reader: Some(remote.clone()),
        ..Default::default()
    };
    let s2 = ObjectStore::open_with(&dir, opts).unwrap();
    // One store per root: the reader reaches the earlier handle too.
    let (meta, body) = s.get_object("bkt", "k").await.unwrap();
    assert!(body.local().is_none(), "its bytes are not on this host");
    let (_, body) = s.get_object("bkt", "k").await.unwrap();
    assert_eq!(meta.size, 16);
    assert_eq!(read_all(body).await, b"hello slow world");
    let (_, body) = s2.get_object("bkt", "k").await.unwrap();
    let chunks: Vec<_> = body.stream(6, 4).try_collect().await.unwrap();
    assert_eq!(chunks.concat(), b"slow");
    // A plain open keeps the installed reader.
    let s3 = ObjectStore::open(&dir).unwrap();
    assert!(s3.get_object("bkt", "k").await.is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Deleting or overwriting a moved object retires its remote segment to remote garbage
/// (never local garbage), tells the hook its size and write time, and the row stays until
/// EVERY copy confirms; a GET still streaming it holds it back from the sweep.
#[tokio::test]
async fn remote_garbage_waits_for_every_copy() {
    let dir = root("tier-rgc");
    let remote = Arc::new(MemRemote::default());
    let seen: Arc<Mutex<Vec<RemoteGarbage>>> = Arc::default();
    let hook_seen = seen.clone();
    let opts = OpenOptions {
        remote_reader: Some(remote.clone()),
        on_remote_retired: Some(Arc::new(move |g: &[RemoteGarbage]| {
            hook_seen.lock().unwrap().extend_from_slice(g)
        })),
        ..Default::default()
    };
    let s = ObjectStore::open_with(&dir, opts).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "k", b"cold bytes", StorageClass::StandardIa).await;
    move_object(&s, &remote, "bkt", "k").await;
    let seg = row(&s, "bkt", "k").segments[0].clone();
    let written = seg.remote.as_ref().unwrap().written;

    let (_, reading) = s.get_object("bkt", "k").await.unwrap();
    s.put_object("bkt", "k", &b"new"[..], "t", None)
        .await
        .unwrap();
    let notices = seen.lock().unwrap().clone();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        (notices[0].id.as_str(), notices[0].size, notices[0].written),
        (seg.id.as_str(), 10, written)
    );
    assert!(!due(&s).contains(&seg.id), "never local garbage");
    assert!(s.claim_remote_due(10).await.unwrap().is_empty(), "pinned");
    assert_eq!(read_all(reading).await, b"cold bytes");

    let due_now = s.claim_remote_due(10).await.unwrap();
    assert_eq!(due_now.len(), 1);
    assert_eq!(due_now[0].copies, copies_for(&seg.id));
    assert!(matches!(
        s.confirm_remote_deleted(&seg.id, "elsewhere").await,
        Err(ObjectError::InvalidArgument(_))
    ));
    assert!(!s.confirm_remote_deleted(&seg.id, TARGETS[0]).await.unwrap());
    assert!(
        !s.confirm_remote_deleted(&seg.id, TARGETS[0]).await.unwrap(),
        "repeat"
    );
    let left = s.claim_remote_due(10).await.unwrap();
    assert_eq!(left[0].copies.len(), 1);
    assert_eq!(left[0].copies[0].target, TARGETS[1]);
    assert!(s.confirm_remote_deleted(&seg.id, TARGETS[1]).await.unwrap());
    assert!(s.claim_remote_due(10).await.unwrap().is_empty());
    assert!(
        s.confirm_remote_deleted(&seg.id, TARGETS[1]).await.unwrap(),
        "gone stays gone"
    );
    assert!(s.all_remote_ids().await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The project-delete handover names every remote segment: live, pending and garbage.
#[tokio::test]
async fn all_remote_ids_names_every_remote_segment() {
    let dir = root("tier-all");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    for k in ["live", "dead"] {
        put_class(&s, "bkt", k, k.as_bytes(), StorageClass::StandardIa).await;
        move_object(&s, &remote, "bkt", k).await;
    }
    s.delete_object("bkt", "dead").await.unwrap();
    let pending = new_segment_id();
    s.add_remote_pending(&pending, 9, &copies_for(&pending))
        .await
        .unwrap();
    let live = row(&s, "bkt", "live").segments[0].id.clone();
    let mut got: Vec<(RemoteState, u64)> = s
        .all_remote_ids()
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            assert_eq!(r.copies, copies_for(&r.id));
            if r.state == RemoteState::Live {
                assert_eq!(r.id, live);
            }
            (r.state, r.size)
        })
        .collect();
    got.sort_by_key(|(_, size)| *size);
    assert_eq!(
        got,
        [
            (RemoteState::Live, 4),
            (RemoteState::Garbage, 4),
            (RemoteState::Pending, 9)
        ]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
