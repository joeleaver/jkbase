use super::*;

#[tokio::test]
async fn multipart_concatenates_parts_in_order() {
    let dir = root("mpu");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("mp-bucket").await.unwrap();
    let uid = s
        .create_multipart("mp-bucket", "big/file", "application/octet-stream", None)
        .await
        .unwrap();
    let first = big(b'h');
    let e1 = s
        .upload_part("mp-bucket", &uid, 1, &first[..], None)
        .await
        .unwrap();
    let e2 = s
        .upload_part("mp-bucket", &uid, 2, &b"world"[..], None)
        .await
        .unwrap();
    assert_eq!(e1, format!("{:x}", Md5::digest(&first)));
    assert_eq!(e2, format!("{:x}", Md5::digest(b"world")));

    let meta = s
        .complete_multipart("mp-bucket", "big/file", &uid, &[1, 2])
        .await
        .unwrap();
    assert_eq!(meta.size, first.len() as u64 + 5);
    assert!(meta.etag.ends_with("-2")); // S3 multipart etag carries the part count
    assert_eq!(
        read_all(s.get_object("mp-bucket", "big/file").await.unwrap().1).await,
        [first.as_slice(), b"world"].concat()
    );

    // The upload id is consumed by complete.
    assert!(matches!(
        s.upload_part("mp-bucket", &uid, 3, &b"x"[..], None).await,
        Err(ObjectError::NoSuchUpload(_))
    ));
    // Bucket can still be emptied + deleted (the .uploads dir was cleaned up).
    s.delete_object("mp-bucket", "big/file").await.unwrap();
    s.delete_bucket("mp-bucket").await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn multipart_abort_discards_parts() {
    let dir = root("mpu-abort");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("ab-bucket").await.unwrap();
    let uid = s
        .create_multipart("ab-bucket", "k", "x", None)
        .await
        .unwrap();
    s.upload_part("ab-bucket", &uid, 1, &b"data"[..], None)
        .await
        .unwrap();
    s.abort_multipart("ab-bucket", &uid).await.unwrap();
    assert!(matches!(
        s.complete_multipart("ab-bucket", "k", &uid, &[1]).await,
        Err(ObjectError::NoSuchUpload(_))
    ));
    assert!(matches!(
        s.head_object("ab-bucket", "k").await,
        Err(ObjectError::NoSuchKey(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn multipart_list_and_sweep() {
    let dir = root("mpu-list");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("sweep-bucket").await.unwrap();
    let uid = s
        .create_multipart(
            "sweep-bucket",
            "pending/obj",
            "application/octet-stream",
            None,
        )
        .await
        .unwrap();
    s.upload_part("sweep-bucket", &uid, 1, &b"part"[..], None)
        .await
        .unwrap();

    let uploads = s.list_multipart_uploads("sweep-bucket").await.unwrap();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].upload_id, uid);
    assert_eq!(uploads[0].key, "pending/obj");

    // Zero seconds max_age -> everything is "stale" (initiated <= now - 0 = now).
    // Use 1s so freshly created upload IS stale only when initiated < now.
    // Force stale by using a tiny threshold: max_age = u64::MAX seconds.
    let removed = s
        .sweep_stale_uploads(Duration::from_secs(u64::MAX / 2))
        .await
        .unwrap();
    // Not stale (just created) — no removal.
    assert_eq!(removed, 0);

    // With max_age=0 every upload is stale.
    let removed = s.sweep_stale_uploads(Duration::from_secs(0)).await.unwrap();
    assert_eq!(removed, 1);
    assert_eq!(
        s.list_multipart_uploads("sweep-bucket")
            .await
            .unwrap()
            .len(),
        0
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A completed multipart object IS its parts' segments — nothing was copied — and a
/// ranged read across part boundaries returns exactly the right bytes. A part that
/// was uploaded but not listed is deleted at complete.
#[tokio::test]
async fn multipart_is_a_manifest_and_ranges_span_segments() {
    let dir = root("manifest");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    // Distinct bytes everywhere, so a misplaced range can't read back equal.
    let pattern = |seed: u8, n: usize| -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    };
    let m = crate::index::MIN_PART_SIZE as usize;
    let parts = [pattern(1, m), pattern(2, m), pattern(3, 11)];
    let uid = s.create_multipart("bkt", "m", "t", None).await.unwrap();
    for (i, p) in parts.iter().enumerate() {
        s.upload_part("bkt", &uid, i as u32 + 1, &p[..], None)
            .await
            .unwrap();
    }
    s.upload_part("bkt", &uid, 9, &b"unused"[..], None)
        .await
        .unwrap();
    assert_eq!(segment_files(&dir), 4);
    s.complete_multipart("bkt", "m", &uid, &[1, 2, 3])
        .await
        .unwrap();
    let r = row(&s, "bkt", "m");
    assert_eq!(
        r.segments.iter().map(|g| g.size).collect::<Vec<_>>(),
        [m as u64, m as u64, 11]
    );
    assert_eq!(
        segment_files(&dir),
        3,
        "the unused part is gone, nothing copied"
    );
    let whole: Vec<u8> = parts.concat();
    let total = whole.len() as u64;
    let (m, t) = (m as u64, total);
    // Starts and lengths on, just before and just after every segment boundary.
    let starts = [0, 1, m - 1, m, m + 1, 2 * m - 1, 2 * m, 2 * m + 5, t - 1];
    for start in starts {
        for len in [0, 1, 2, 7, m - 1, m, m + 2, t - start] {
            let len = len.min(t - start);
            let (_, body) = s.get_object("bkt", "m").await.unwrap();
            let got: Vec<_> = body.stream(start, len).try_collect().await.unwrap();
            assert!(
                got.concat() == whole[start as usize..(start + len) as usize],
                "[{start}, +{len})"
            );
        }
    }
    assert!(due(&s).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// As in S3, every part but the last must be at least 5 MiB. A refused complete
/// changes nothing: re-uploading the small part lets it complete. A lone part (the
/// last) may be any size.
#[tokio::test]
async fn non_final_parts_must_meet_the_minimum() {
    let dir = root("mp-min");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let uid = s.create_multipart("bkt", "k", "t", None).await.unwrap();
    let mut short = big(b'a');
    short.pop();
    s.upload_part("bkt", &uid, 1, &short[..], None)
        .await
        .unwrap();
    s.upload_part("bkt", &uid, 2, &b"tail"[..], None)
        .await
        .unwrap();
    assert!(matches!(
        s.complete_multipart("bkt", "k", &uid, &[1, 2]).await,
        Err(ObjectError::EntityTooSmall(1))
    ));
    let first = big(b'a');
    s.upload_part("bkt", &uid, 1, &first[..], None)
        .await
        .unwrap();
    s.complete_multipart("bkt", "k", &uid, &[1, 2])
        .await
        .unwrap();
    assert_eq!(
        s.head_object("bkt", "k").await.unwrap().size,
        first.len() as u64 + 4
    );

    let lone = s.create_multipart("bkt", "one", "t", None).await.unwrap();
    s.upload_part("bkt", &lone, 1, &b"x"[..], None)
        .await
        .unwrap();
    s.complete_multipart("bkt", "one", &lone, &[1])
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn complete_requires_ascending_parts() {
    let dir = root("mp-order");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let uid = s.create_multipart("bkt", "k", "t", None).await.unwrap();
    let first = big(b'a');
    s.upload_part("bkt", &uid, 1, &first[..], None)
        .await
        .unwrap();
    s.upload_part("bkt", &uid, 2, &b"b"[..], None)
        .await
        .unwrap();
    for bad in [&[2, 1][..], &[1, 1, 2][..]] {
        assert!(matches!(
            s.complete_multipart("bkt", "k", &uid, bad).await,
            Err(ObjectError::InvalidPartOrder)
        ));
    }
    // A refused complete changed nothing: the upload still completes.
    s.complete_multipart("bkt", "k", &uid, &[1, 2])
        .await
        .unwrap();
    assert_eq!(
        read_all(s.get_object("bkt", "k").await.unwrap().1).await,
        [first.as_slice(), b"b"].concat()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn bucket_with_an_unfinished_upload_is_not_empty() {
    let dir = root("busy-bucket");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let uid = s.create_multipart("bkt", "k", "t", None).await.unwrap();
    assert!(matches!(
        s.delete_bucket("bkt").await,
        Err(ObjectError::BucketNotEmpty(_))
    ));
    s.abort_multipart("bkt", &uid).await.unwrap();
    s.delete_bucket("bkt").await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Overwrites, deletes, part re-uploads and aborts delete the bytes they replace
/// right away: churn never piles up unaccounted bytes on the shared disk (the byte
/// quota lets a net-zero overwrite through, so retained garbage would bypass it).
#[tokio::test]
async fn churn_leaves_no_garbage_on_disk() {
    let dir = root("churn");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    for i in 0..50u8 {
        s.put_object("bkt", "k", &[i; 1000][..], "t", None)
            .await
            .unwrap();
    }
    assert_eq!(segment_files(&dir), 1);
    let uid = s.create_multipart("bkt", "m", "t", None).await.unwrap();
    for _ in 0..20 {
        s.upload_part("bkt", &uid, 1, &b"part"[..], None)
            .await
            .unwrap();
    }
    assert_eq!(segment_files(&dir), 2);
    s.abort_multipart("bkt", &uid).await.unwrap();
    s.delete_object("bkt", "k").await.unwrap();
    assert_eq!(segment_files(&dir), 0);
    assert!(due(&s).is_empty(), "nothing left for the sweeper");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Staged parts are capped per project (zero-byte parts cost rows and files the byte
/// quota can't see), re-uploading an existing part number still works, and the stale-
/// upload sweep retires a bounded number of parts per pass.
#[tokio::test]
async fn staged_parts_are_capped_and_swept_in_bounded_passes() {
    let dir = root("staged-cap");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let cap = crate::index::MAX_STAGED_PARTS as u32; // 50 under test
    let mut uploads = Vec::new();
    for u in 0..3 {
        let uid = s
            .create_multipart("bkt", &format!("k{u}"), "t", None)
            .await
            .unwrap();
        for pn in 1..=20 {
            let r = s.upload_part("bkt", &uid, pn, &b""[..], None).await;
            let staged = u * 20 + pn;
            if staged <= cap {
                r.unwrap();
            } else {
                assert!(
                    matches!(r, Err(ObjectError::InvalidArgument(_))),
                    "part {staged}: {r:?}"
                );
            }
        }
        uploads.push(uid);
    }
    // At the cap, an existing part number can still be re-uploaded.
    s.upload_part("bkt", &uploads[0], 1, &b"again"[..], None)
        .await
        .unwrap();
    assert_eq!(segment_files(&dir), cap as usize);
    // 50 staged parts, 20 retired per pass: three passes, never more than one upload's
    // worth (20 parts) in one.
    let mut passes = 0;
    while !s.list_multipart_uploads("bkt").await.unwrap().is_empty() {
        assert_eq!(s.sweep_stale_uploads(Duration::ZERO).await.unwrap(), 1);
        passes += 1;
    }
    assert_eq!(passes, 3);
    assert_eq!(segment_files(&dir), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn upload_tier_reports_the_class_and_every_staged_byte() {
    let dir = root("mpu-tier");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("tier-bucket").await.unwrap();
    let uid = s
        .create_multipart_with(
            "tier-bucket",
            "k",
            "text/plain",
            None,
            StorageClass::StandardIa,
        )
        .await
        .unwrap();
    assert_eq!(
        s.upload_tier("tier-bucket", &uid).await.unwrap(),
        (StorageClass::StandardIa, 0)
    );
    s.upload_part("tier-bucket", &uid, 1, &b"hello"[..], None)
        .await
        .unwrap();
    s.upload_part("tier-bucket", &uid, 2, &b"abc"[..], None)
        .await
        .unwrap();
    // A re-uploaded part replaces, never adds to, what is staged.
    s.upload_part("tier-bucket", &uid, 2, &b"ab"[..], None)
        .await
        .unwrap();
    assert_eq!(
        s.upload_tier("tier-bucket", &uid).await.unwrap(),
        (StorageClass::StandardIa, 7)
    );

    let std_uid = s
        .create_multipart("tier-bucket", "k2", "text/plain", None)
        .await
        .unwrap();
    assert_eq!(
        s.upload_tier("tier-bucket", &std_uid).await.unwrap(),
        (StorageClass::Standard, 0)
    );
    // A completed upload is gone.
    s.complete_multipart("tier-bucket", "k2", &std_uid, &[])
        .await
        .unwrap_err();
    s.abort_multipart("tier-bucket", &std_uid).await.unwrap();
    assert!(matches!(
        s.upload_tier("tier-bucket", &std_uid).await,
        Err(ObjectError::NoSuchUpload(_))
    ));
    assert!(matches!(
        s.upload_tier("no-bucket", &uid).await,
        Err(ObjectError::NoSuchBucket(_))
    ));
    let _ = std::fs::remove_dir_all(&dir);
}
