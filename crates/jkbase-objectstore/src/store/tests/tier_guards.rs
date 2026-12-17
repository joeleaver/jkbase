//! The slow tier's guards against its own bugs and damaged rows: an id never names two
//! segments, a bad row never hides remote bytes or stalls the sweep, a held row never
//! starves the claim, and an index this binary can't read is refused.

use super::*;

/// An id already naming a segment anywhere (local live, local garbage, awaiting a backup,
/// remote live, remote pending, remote garbage) is refused as a new remote pending id.
#[tokio::test]
async fn a_remote_pending_id_never_reuses_a_segment_id() {
    let dir = root("tier-ids");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let ix = &s.inner.index;
    let reused = |id: &str| {
        let r = ix.add_remote_pending(id, 1, &copies_for(id), now_secs());
        assert!(
            matches!(r, Err(ObjectError::InvalidArgument(_))),
            "{id}: {r:?}"
        );
    };

    put_class(&s, "bkt", "std", b"local", StorageClass::Standard).await;
    let live_local = row(&s, "bkt", "std").segments[0].id.clone();
    assert!(
        s.add_remote_pending(&live_local, 1, &copies_for(&live_local))
            .await
            .is_err(),
        "a live local segment"
    );

    put_class(&s, "bkt", "cold", b"cold", StorageClass::StandardIa).await;
    let awaiting = row(&s, "bkt", "cold").segments[0].id.clone();
    move_object(&s, &remote, "bkt", "cold").await;
    let remote_live = row(&s, "bkt", "cold").segments[0].id.clone();
    reused(&awaiting);
    reused(&remote_live);

    let (_, reading) = s.get_object("bkt", "std").await.unwrap();
    s.delete_object("bkt", "std").await.unwrap();
    assert!(due(&s).contains(&live_local));
    reused(&live_local); // now local garbage, held by the GET
    drop(reading);

    s.delete_object("bkt", "cold").await.unwrap();
    assert_eq!(
        ix.remote_garbage_ids().unwrap(),
        std::slice::from_ref(&remote_live)
    );
    reused(&remote_live);

    let pending = new_segment_id();
    s.add_remote_pending(&pending, 1, &copies_for(&pending))
        .await
        .unwrap();
    reused(&pending);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every copy must be fully named: a delete at a versioned target needs the version id.
#[tokio::test]
async fn a_copy_without_a_version_id_is_refused() {
    let dir = root("tier-version");
    let s = ObjectStore::open(&dir).unwrap();
    let id = new_segment_id();
    let mut copies = copies_for(&id);
    copies[1].version_id.clear();
    assert!(matches!(
        s.add_remote_pending(&id, 1, &copies).await,
        Err(ObjectError::InvalidArgument(_))
    ));
    s.add_remote_pending(&id, 1, &copies_for(&id))
        .await
        .unwrap();
    let rec = s.all_remote_ids().await.unwrap();
    assert_eq!(
        rec[0].copies[1].version_id,
        format!("v-{id}-{}", TARGETS[1])
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// One unreadable remote pending row is skipped (and kept); the sweep still turns every
/// other stale row into garbage and hands out the garbage behind it.
#[tokio::test]
async fn a_corrupt_pending_row_does_not_stall_the_sweep() {
    let dir = root("tier-bad-pending");
    let s = ObjectStore::open(&dir).unwrap();
    let ix = &s.inner.index;
    let old = now_secs() - crate::index::PENDING_ORPHAN_AGE - 1;
    let (a, b) = (new_segment_id(), new_segment_id());
    ix.add_remote_pending(&a, 1, &copies_for(&a), old).unwrap();
    ix.put_raw_remote_row("remote_pending", "0-corrupt", b"{not json")
        .unwrap();
    ix.add_remote_pending(&b, 1, &copies_for(&b), old).unwrap();
    let mut got: Vec<String> = s
        .claim_remote_due(10)
        .await
        .unwrap()
        .into_iter()
        .map(|g| g.id)
        .collect();
    got.sort();
    let mut want = vec![a, b];
    want.sort();
    assert_eq!(got, want);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A row a GET still holds is passed over without taking a place in the limit, so the
/// rows behind it are still handed out.
#[tokio::test]
async fn held_garbage_does_not_count_against_the_limit() {
    let dir = root("tier-held");
    let remote = Arc::new(MemRemote::default());
    let opts = OpenOptions {
        remote_reader: Some(remote.clone()),
        on_remote_retired: None,
    };
    let s = ObjectStore::open_with(&dir, opts).unwrap();
    s.create_bucket("bkt").await.unwrap();
    for k in ["a", "b", "c"] {
        put_class(&s, "bkt", k, k.as_bytes(), StorageClass::StandardIa).await;
        move_object(&s, &remote, "bkt", k).await;
    }
    let ids: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|k| row(&s, "bkt", k).segments[0].id.clone())
        .collect();
    // Ids are time-ordered, so "a" is first in the table: hold it.
    let (_, reading) = s.get_object("bkt", "a").await.unwrap();
    for k in ["a", "b", "c"] {
        s.delete_object("bkt", k).await.unwrap();
    }
    let first = s.claim_remote_due(1).await.unwrap();
    assert_eq!(first.len(), 1);
    assert_ne!(first[0].id, ids[0], "the held row is skipped, not counted");
    assert_eq!(s.claim_remote_due(10).await.unwrap().len(), 2);
    assert_eq!(read_all(reading).await, b"a");
    assert_eq!(s.claim_remote_due(10).await.unwrap().len(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The project-delete listing fails on any row it can't read, rather than return a list
/// without that row's remote bytes (the caller would then delete their only record).
#[tokio::test]
async fn all_remote_ids_refuses_an_unreadable_row() {
    for table in ["manifests", "remote_pending", "remote_garbage"] {
        let dir = root(&format!("tier-all-bad-{table}"));
        let s = ObjectStore::open(&dir).unwrap();
        let id = new_segment_id();
        s.add_remote_pending(&id, 1, &copies_for(&id))
            .await
            .unwrap();
        assert_eq!(s.all_remote_ids().await.unwrap().len(), 1);
        s.inner
            .index
            .put_raw_remote_row(table, "0-corrupt", b"{not json")
            .unwrap();
        assert!(
            matches!(s.all_remote_ids().await, Err(ObjectError::CorruptMeta(_))),
            "{table}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// `move_source` pins its segment: a customer's overwrite mid-copy retires it, but the
/// sweep can't delete it until the stream is dropped, so the copy reads the old bytes
/// whole.
#[tokio::test]
async fn move_source_keeps_its_bytes_through_an_overwrite() {
    let dir = root("tier-src-pin");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "k", b"original", StorageClass::StandardIa).await;
    let job = s.next_to_move(None, 1).await.unwrap().remove(0);
    let seg = job.segments[0].clone();
    let stream = s.move_source(&seg).await.unwrap();
    put_class(&s, "bkt", "k", b"overwrite", StorageClass::StandardIa).await;
    assert!(due(&s).contains(&seg.id));
    assert_eq!(
        s.collect_garbage().await.unwrap(),
        0,
        "pinned by the stream"
    );
    assert!(local(&dir).exists(&seg.id));
    let chunks: Vec<_> = stream.try_collect().await.unwrap();
    assert_eq!(chunks.concat(), b"original");
    assert_eq!(s.collect_garbage().await.unwrap(), 1);
    assert!(!local(&dir).exists(&seg.id));
    let _ = std::fs::remove_dir_all(&dir);
}

/// An index stamped with a newer layout is refused, not misread; a layout-2 index is
/// stamped with the current layout on open.
#[tokio::test]
async fn an_index_from_a_newer_binary_is_refused() {
    let dir = root("tier-layout");
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.inner.index.layout().unwrap(), crate::index::LAYOUT);
    s.inner.index.set_layout(crate::index::LAYOUT_V2).unwrap();
    drop(s);
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.inner.index.layout().unwrap(), crate::index::LAYOUT);
    s.inner.index.set_layout(crate::index::LAYOUT + 1).unwrap();
    drop(s);
    assert!(ObjectStore::open(&dir).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
