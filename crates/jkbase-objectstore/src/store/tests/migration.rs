use super::*;

/// A layout-1 store (all three file-name tiers, an in-flight multipart upload, a CORS
/// sidecar, temp junk) opens as the same store: same keys, bytes and metadata, the
/// upload still completes, and the legacy tree is gone.
#[tokio::test]
async fn a_layout_one_store_migrates_on_open() {
    let dir = root("migrate");
    std::fs::create_dir_all(&dir).unwrap();
    let keys = ["a.txt".to_string(), key_of(150, "b64"), key_of(900, "hash")];
    for k in &keys {
        legacy_object(&dir, "bkt", k, k.as_bytes());
    }
    std::fs::create_dir_all(dir.join("empty-bucket")).unwrap();
    std::fs::write(dir.join("bkt").join(".tmp.1.2"), b"junk").unwrap();
    std::fs::create_dir_all(dir.join(".cors")).unwrap();
    std::fs::write(dir.join(".cors").join("bkt.json"), r#"{"rules":[]}"#).unwrap();
    let up = dir.join("bkt").join(".uploads").join("00ab");
    std::fs::create_dir_all(&up).unwrap();
    std::fs::write(
        up.join("info.json"),
        serde_json::to_vec(&UploadInfo {
            key: "mp".into(),
            content_type: "t".into(),
            initiated: 0,
            cache_control: None,
            storage_class: StorageClass::Standard,
        })
        .unwrap(),
    )
    .unwrap();
    let first = big(b'h');
    std::fs::write(up.join("part-1"), &first).unwrap();
    std::fs::write(up.join("part-1.md5"), Md5::digest(&first)).unwrap();

    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.list_buckets().await.unwrap(), ["bkt", "empty-bucket"]);
    for k in &keys {
        let (meta, body) = s.get_object("bkt", k).await.unwrap();
        assert_eq!(&meta.key, k);
        assert_eq!(meta.size, k.len() as u64);
        assert_eq!(meta.cache_control.as_deref(), Some("max-age=60"));
        assert_eq!(read_all(body).await, k.as_bytes());
    }
    assert_eq!(s.usage_counts().await.unwrap(), (2, 3));
    assert!(s.get_bucket_cors("bkt").await.unwrap().is_some());
    let uploads = s.list_multipart_uploads("bkt").await.unwrap();
    assert_eq!((uploads.len(), uploads[0].key.as_str()), (1, "mp"));
    assert!(uploads[0].initiated > 0, "legacy upload got its mtime");
    s.upload_part("bkt", "00ab", 2, &b"world"[..], None)
        .await
        .unwrap();
    s.complete_multipart("bkt", "mp", "00ab", &[1, 2])
        .await
        .unwrap();
    assert_eq!(
        read_all(s.get_object("bkt", "mp").await.unwrap().1).await,
        [first.as_slice(), b"world"].concat()
    );
    assert_eq!(root_entries(&dir), [INDEX_FILE, SEGMENTS_DIR]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A migration interrupted after hiding a bucket and committing some of it re-runs
/// cleanly: no object is doubled, the bytes are right, and the redundant link from
/// the first pass is garbage.
#[tokio::test]
async fn an_interrupted_migration_reruns_cleanly() {
    let dir = root("migrate-twice");
    std::fs::create_dir_all(&dir).unwrap();
    legacy_object(&dir, "bkt", "k", b"first");
    drop(ObjectStore::open(&dir).unwrap());
    // As if the first run died after committing but before unlinking.
    legacy_object(&dir, "bkt", "k", b"first");
    std::fs::rename(dir.join("bkt"), dir.join(".migrating-bkt")).unwrap();
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.usage_counts().await.unwrap(), (1, 1));
    assert_eq!(
        read_all(s.get_object("bkt", "k").await.unwrap().1).await,
        b"first"
    );
    assert_eq!(due(&s).len(), 1, "the first pass's link is garbage");
    assert_eq!(root_entries(&dir), [INDEX_FILE, SEGMENTS_DIR]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Content an older binary wrote after the migration (a rollback) is never stranded:
/// the next open migrates it, and it wins over what the index had, being newer.
#[tokio::test]
async fn writes_from_a_rolled_back_binary_are_picked_up() {
    let dir = root("rollback");
    std::fs::create_dir_all(&dir).unwrap();
    legacy_object(&dir, "bkt", "k", b"v1");
    drop(ObjectStore::open(&dir).unwrap());
    // The older binary sees no buckets (they were all migrated); its writes recreate
    // a layout-1 bucket directory.
    legacy_object(&dir, "bkt", "k", b"v2-from-old-binary");
    legacy_object(&dir, "other", "n", b"new");
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(
        read_all(s.get_object("bkt", "k").await.unwrap().1).await,
        b"v2-from-old-binary"
    );
    assert_eq!(
        read_all(s.get_object("other", "n").await.unwrap().1).await,
        b"new"
    );
    assert_eq!(root_entries(&dir), [INDEX_FILE, SEGMENTS_DIR]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Only a sidecar under its own key's name was ever served; one that isn't (or that
/// doesn't parse) is not migrated — and not deleted: its bucket's leftovers are set
/// aside under `.unmigrated/`, out of every later migration's way.
#[tokio::test]
async fn unreadable_legacy_objects_are_set_aside() {
    let dir = root("migrate-bad");
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = (key_of(300, "a"), key_of(300, "b"));
    legacy_object(&dir, "bkt", &a, b"A");
    legacy_object(&dir, "bkt", "fine", b"ok");
    let (sa, sb) = (
        crate::legacy::object_stem(&a),
        crate::legacy::object_stem(&b),
    );
    for suffix in ["", ".meta"] {
        std::fs::rename(
            dir.join("bkt").join(format!("{sa}{suffix}")),
            dir.join("bkt").join(format!("{sb}{suffix}")),
        )
        .unwrap();
    }
    let s = ObjectStore::open(&dir).unwrap();
    assert!(matches!(
        s.get_object("bkt", &b).await,
        Err(ObjectError::NoSuchKey(_))
    ));
    assert!(matches!(
        s.get_object("bkt", &a).await,
        Err(ObjectError::NoSuchKey(_))
    ));
    assert_eq!(
        read_all(s.get_object("bkt", "fine").await.unwrap().1).await,
        b"ok"
    );
    let aside: Vec<_> = std::fs::read_dir(dir.join(".unmigrated"))
        .unwrap()
        .collect();
    assert_eq!(aside.len(), 1);
    assert!(
        aside[0]
            .as_ref()
            .unwrap()
            .path()
            .join(format!("{sb}.meta"))
            .exists()
    );
    drop(s);
    // Set aside means set aside: reopening doesn't try again.
    assert!(
        !crate::legacy::needs_migration(&dir, &Index::open(&dir.join(INDEX_FILE)).unwrap())
            .unwrap()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
