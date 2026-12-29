use super::*;

#[tokio::test]
async fn put_get_head_delete_round_trip() {
    let dir = root("rt");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("my-bucket").await.unwrap();
    let body = b"hello object store";
    let meta = s
        .put_object("my-bucket", "a/b/c.txt", &body[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(meta.size, body.len() as u64);
    // S3 etag = hex md5 of the bytes.
    assert_eq!(meta.etag, format!("{:x}", Md5::digest(body)));

    let (m2, f) = s.get_object("my-bucket", "a/b/c.txt").await.unwrap();
    assert_eq!(m2, meta);
    assert_eq!(read_all(f).await, body);
    assert_eq!(
        s.head_object("my-bucket", "a/b/c.txt")
            .await
            .unwrap()
            .content_type,
        "text/plain"
    );

    s.delete_object("my-bucket", "a/b/c.txt").await.unwrap();
    assert!(matches!(
        s.head_object("my-bucket", "a/b/c.txt").await,
        Err(ObjectError::NoSuchKey(_))
    ));
    // Delete is idempotent.
    s.delete_object("my-bucket", "a/b/c.txt").await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn flat_keyspace_no_file_dir_conflict() {
    let dir = root("flat");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("flatbucket").await.unwrap();
    // In a hierarchical FS `a/b` and `a/b/c` would conflict; hex keys avoid it.
    s.put_object("flatbucket", "a/b", &b"1"[..], "x", None)
        .await
        .unwrap();
    s.put_object("flatbucket", "a/b/c", &b"2"[..], "x", None)
        .await
        .unwrap();
    assert_eq!(
        read_all(s.get_object("flatbucket", "a/b").await.unwrap().1).await,
        b"1"
    );
    assert_eq!(
        read_all(s.get_object("flatbucket", "a/b/c").await.unwrap().1).await,
        b"2"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn upload_deadline_is_size_aware_clamped_to_floor_and_ceiling() {
    // Unknown / small uploads get the floor; a large declared length scales the
    // budget; a hostile huge declared length is bounded by the ceiling (so it
    // can't be used to hold a connection open for days/years).
    assert_eq!(upload_deadline(None), MIN_UPLOAD_DEADLINE);
    assert_eq!(upload_deadline(Some(1024)), MIN_UPLOAD_DEADLINE); // tiny -> floor
    assert_eq!(upload_deadline(Some(0)), MIN_UPLOAD_DEADLINE);
    // 16 GiB (the default quota) at the 1 MiB/s floor rate = 16384s: above the
    // floor, below the 6h ceiling -> used as-is.
    let dq = 16u64 * 1024 * 1024 * 1024;
    assert_eq!(
        upload_deadline(Some(dq)),
        Duration::from_secs(dq / MIN_UPLOAD_RATE)
    );
    assert!(upload_deadline(Some(dq)) > MIN_UPLOAD_DEADLINE);
    assert!(upload_deadline(Some(dq)) <= MAX_UPLOAD_DEADLINE);
    // A hostile / large-quota declared length is clamped to the ceiling, NOT years.
    assert_eq!(upload_deadline(Some(u64::MAX)), MAX_UPLOAD_DEADLINE);
    assert_eq!(upload_deadline(Some(1024u64.pow(5))), MAX_UPLOAD_DEADLINE); // 1 PiB
}

#[tokio::test]
async fn errors_for_missing_bucket_and_invalid_names() {
    let dir = root("err");
    let s = ObjectStore::open(&dir).unwrap();
    assert!(matches!(
        s.put_object("nope", "k", &b""[..], "x", None).await,
        Err(ObjectError::NoSuchBucket(_))
    ));
    assert!(matches!(
        s.create_bucket("AB").await,
        Err(ObjectError::InvalidBucketName(_))
    )); // too short + uppercase
    s.create_bucket("ok-bucket").await.unwrap();
    assert!(matches!(
        s.create_bucket("ok-bucket").await,
        Err(ObjectError::BucketAlreadyExists(_))
    ));
    s.put_object("ok-bucket", "k", &b"x"[..], "x", None)
        .await
        .unwrap();
    assert!(matches!(
        s.delete_bucket("ok-bucket").await,
        Err(ObjectError::BucketNotEmpty(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn content_sha256_binding() {
    use sha2::{Digest as Sha2Digest, Sha256};
    let dir = root("sha256");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("sha-bucket").await.unwrap();
    let body = b"content to verify";
    let correct = format!("{:x}", Sha256::digest(body));
    // Correct hash -> succeeds.
    s.put_object("sha-bucket", "k", &body[..], "x", Some(&correct))
        .await
        .unwrap();
    // Wrong hash -> ContentSha256Mismatch.
    assert!(matches!(
        s.put_object("sha-bucket", "k", &body[..], "x", Some("aaaa"))
            .await,
        Err(ObjectError::ContentSha256Mismatch)
    ));
    // None -> no check.
    s.put_object("sha-bucket", "k", &body[..], "x", None)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn keys_up_to_the_s3_limit_round_trip() {
    let dir = root("longkeys");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    // Either side of every boundary the layout-1 file names had, and the S3 limit.
    for n in [
        1, 116, 117, 123, 124, 125, 126, 127, 186, 187, 255, 512, 1024,
    ] {
        let key = key_of(n, "a");
        let body = format!("body-{n}");
        let meta = s
            .put_object("bkt", &key, body.as_bytes(), "text/plain", None)
            .await
            .unwrap_or_else(|e| panic!("put {n}-byte key: {e}"));
        assert_eq!(meta.key, key);
        let (got, f) = s.get_object("bkt", &key).await.unwrap();
        assert_eq!(got.key, key);
        assert_eq!(read_all(f).await, body.as_bytes(), "{n}-byte key");
        assert_eq!(
            s.head_object("bkt", &key).await.unwrap().size,
            body.len() as u64
        );
    }
    assert_eq!(s.usage_counts().await.unwrap(), (1, 13));

    // One past the limit is a clean InvalidKey on every path — never an I/O error.
    let over = key_of(1025, "a");
    assert!(matches!(
        s.put_object("bkt", &over, &b"x"[..], "t", None).await,
        Err(ObjectError::InvalidKey(_))
    ));
    assert!(matches!(
        s.get_object("bkt", &over).await,
        Err(ObjectError::InvalidKey(_))
    ));
    assert!(matches!(
        s.create_multipart("bkt", &over, "t", None).await,
        Err(ObjectError::InvalidKey(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn long_keys_overwrite_delete_and_multipart() {
    let dir = root("longops");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let key = key_of(700, "a");
    s.put_object("bkt", &key, &b"one"[..], "t", None)
        .await
        .unwrap();
    s.put_object("bkt", &key, &b"two!"[..], "t", None)
        .await
        .unwrap();
    assert_eq!(s.usage_counts().await.unwrap(), (1, 1));
    assert_eq!(s.object_size("bkt", &key).await.unwrap(), Some(4));
    s.delete_object("bkt", &key).await.unwrap();
    assert!(matches!(
        s.get_object("bkt", &key).await,
        Err(ObjectError::NoSuchKey(_))
    ));

    let mp = key_of(1024, "mp");
    let id = s.create_multipart("bkt", &mp, "t", None).await.unwrap();
    let first = big(b'h');
    s.upload_part("bkt", &id, 1, &first[..], None)
        .await
        .unwrap();
    s.upload_part("bkt", &id, 2, &b"world"[..], None)
        .await
        .unwrap();
    s.complete_multipart("bkt", &mp, &id, &[1, 2])
        .await
        .unwrap();
    assert_eq!(
        read_all(s.get_object("bkt", &mp).await.unwrap().1).await,
        [first.as_slice(), b"world"].concat()
    );
    s.delete_object("bkt", &mp).await.unwrap();
    s.delete_bucket("bkt").await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Deleting a store's root under an open handle (project deleted and re-registered
/// with the same id) makes the handle stale; reopening gives a fresh, empty store,
/// and the stale handle can't write segments into the new incarnation.
#[tokio::test]
async fn a_recreated_root_is_a_new_store() {
    let dir = root("recreate");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    assert!(s.is_current());
    assert!(Arc::ptr_eq(
        &s.inner,
        &ObjectStore::open(&dir).unwrap().inner
    ));
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!s.is_current());
    let fresh = ObjectStore::open(&dir).unwrap();
    assert!(fresh.is_current() && !Arc::ptr_eq(&s.inner, &fresh.inner));
    assert!(fresh.list_buckets().await.unwrap().is_empty());
    assert!(
        s.put_object("bkt", "k", &b"x"[..], "t", None)
            .await
            .is_err()
    );
    assert_eq!(segment_files(&dir), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A missing bucket is reported before a bad key or upload id, as before.
#[tokio::test]
async fn missing_bucket_wins_over_bad_names() {
    let dir = root("precedence");
    let s = ObjectStore::open(&dir).unwrap();
    let long = "k".repeat(1025);
    assert!(matches!(
        s.get_object("nope", &long).await,
        Err(ObjectError::NoSuchBucket(_))
    ));
    assert!(matches!(
        s.head_object("nope", &long).await,
        Err(ObjectError::NoSuchBucket(_))
    ));
    assert!(matches!(
        s.delete_object("nope", &long).await,
        Err(ObjectError::NoSuchBucket(_))
    ));
    assert!(matches!(
        s.upload_part("nope", "zz", 1, &b"x"[..], None).await,
        Err(ObjectError::NoSuchBucket(_))
    ));
    s.create_bucket("bkt").await.unwrap();
    assert!(matches!(
        s.get_object("bkt", &long).await,
        Err(ObjectError::InvalidKey(_))
    ));
    assert!(matches!(
        s.abort_multipart("bkt", &"a".repeat(100)).await,
        Err(ObjectError::NoSuchUpload(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The files a reader with its own disk limits gets: the object looked up, whole and in order,
/// whatever becomes of its key meanwhile.
#[tokio::test]
async fn local_files_are_pinned_and_of_the_version_looked_up() {
    let dir = root("local-files");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "k", &b"old"[..], "x", None)
        .await
        .unwrap();
    let (meta, body) = s.get_object("bkt", "k").await.unwrap();
    let local = body.local().unwrap();
    s.put_object("bkt", "k", &b"newer"[..], "x", None)
        .await
        .unwrap();
    s.delete_object("bkt", "k").await.unwrap();
    assert_eq!(s.collect_garbage().await.unwrap(), 0, "pinned");
    let mut all = Vec::new();
    for (path, size) in &local.parts {
        let part = std::fs::read(path).unwrap();
        assert_eq!(part.len() as u64, *size);
        all.extend(part);
    }
    assert_eq!((all.as_slice(), meta.size), (&b"old"[..], 3));
    let _ = std::fs::remove_dir_all(&dir);
}
