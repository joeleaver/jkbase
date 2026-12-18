//! Against a real, versioned, Object-Lock bucket (OVH Virginia in practice). Ignored by
//! default; run by hand with throwaway data and keys:
//!
//! ```text
//! JKBASE_S3_LIVE_ENDPOINT=https://… JKBASE_S3_LIVE_REGION=… JKBASE_S3_LIVE_BUCKET=… \
//! JKBASE_S3_LIVE_HOST_ACCESS=… JKBASE_S3_LIVE_HOST_SECRET=… \
//! JKBASE_S3_LIVE_KEEPER_ACCESS=… JKBASE_S3_LIVE_KEEPER_SECRET=… \
//!   cargo test -p jkbase-s3 --test live -- --ignored --nocapture
//! ```
//!
//! The *host* key may add and read; the *keeper* key may also read and extend locks and
//! delete versions. Everything this writes stays locked for the bucket's default period.

use jkbase_s3::{S3Client, S3Config, StorageClass, VersionKind};
use std::time::{SystemTime, UNIX_EPOCH};

fn env(name: &str) -> String {
    std::env::var(format!("JKBASE_S3_LIVE_{name}"))
        .unwrap_or_else(|_| panic!("set JKBASE_S3_LIVE_{name}"))
}

fn client(who: &str) -> S3Client {
    S3Client::new(S3Config {
        endpoint: env("ENDPOINT"),
        region: env("REGION"),
        bucket: env("BUCKET"),
        access_key: env(&format!("{who}_ACCESS")),
        secret_key: env(&format!("{who}_SECRET")),
        allow_http: false,
        forbid_host: None,
    })
    .unwrap()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
#[ignore = "needs a live bucket and keys"]
async fn versions_locks_and_ranges_against_a_live_bucket() {
    let host = client("HOST");
    let keeper = client("KEEPER");
    let prefix = format!("jkbase-s3-live/{}/", now());

    // Two versions under one name: each keeps its own id, bytes and lock.
    let key = format!("{prefix}small");
    let v1 = host
        .put_bytes(
            &key,
            b"first version".to_vec().into(),
            StorageClass::InfrequentAccess,
        )
        .await
        .unwrap();
    let v2 = host
        .put_bytes(
            &key,
            b"second".to_vec().into(),
            StorageClass::InfrequentAccess,
        )
        .await
        .unwrap();
    assert_ne!(v1.version_id, v2.version_id);
    assert_eq!(
        &host.get_bytes(&key, &v1.version_id, 1024).await.unwrap()[..],
        b"first version"
    );
    assert_eq!(
        &host.get_range(&key, &v1.version_id, 6..13).await.unwrap()[..],
        b"version"
    );
    let head = host
        .head(&key, Some(&v1.version_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(head.size, 13);
    assert_eq!(head.storage_class, "STANDARD_IA");
    assert_eq!(head.lock_mode.as_deref(), Some("COMPLIANCE"));
    let until = head
        .retain_until
        .expect("the bucket's default lock applies");
    assert!(until > now());
    assert_eq!(
        host.head(&key, None).await.unwrap().unwrap().version_id,
        v2.version_id
    );

    // The host key can't delete; nobody can while the lock holds.
    assert!(host.delete_version(&key, &v1.version_id).await.is_err());
    assert!(keeper.delete_version(&key, &v1.version_id).await.is_err());

    // The keeper reads and extends the lock; it can't shorten it.
    let r = keeper
        .get_retention(&key, &v1.version_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((r.mode.as_str(), r.retain_until), ("COMPLIANCE", until));
    keeper
        .extend_retention(&key, &v1.version_id, until + 86_400)
        .await
        .unwrap();
    let r = keeper
        .get_retention(&key, &v1.version_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.retain_until, until + 86_400);
    assert!(
        keeper
            .extend_retention(&key, &v1.version_id, until)
            .await
            .is_err()
    );
    // The host key may not touch locks at all.
    assert!(
        host.extend_retention(&key, &v2.version_id, until + 86_400)
            .await
            .is_err()
    );

    // A multipart upload (3 parts at S3's 5 MiB minimum) round-trips byte for byte.
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("big");
    let data: Vec<u8> = (0..11 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &data).unwrap();
    let big = format!("{prefix}big");
    let mp = client("HOST").with_multipart(5 << 20, 5 << 20).unwrap();
    let put = mp
        .put_file(&big, &src, StorageClass::InfrequentAccess)
        .await
        .unwrap();
    assert_eq!(put.size, data.len() as u64);
    let back = dir.path().join("back");
    host.get_to_file(&big, &put.version_id, &back, put.size)
        .await
        .unwrap();
    // Never over an existing file, and a wrong expected size is refused (and leaves nothing).
    assert!(
        host.get_to_file(&big, &put.version_id, &back, put.size)
            .await
            .is_err()
    );
    let other = dir.path().join("other");
    assert!(
        host.get_to_file(&big, &put.version_id, &other, put.size - 1)
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        2,
        "temp files left behind"
    );
    assert!(std::fs::read(&back).unwrap() == data);

    // The listing shows every version, newest flagged.
    let listed = keeper.list_versions(&prefix, 100).await.unwrap();
    let ids: Vec<_> = listed
        .iter()
        .filter(|v| v.kind == VersionKind::Object)
        .map(|v| v.version_id.as_str())
        .collect();
    for v in [&v1.version_id, &v2.version_id, &put.version_id] {
        assert!(ids.contains(&v.as_str()), "{v} missing from the listing");
    }
    assert!(
        listed
            .iter()
            .any(|v| v.version_id == v2.version_id && v.is_latest)
    );
    eprintln!("wrote under {prefix}; locked until {until} (+1 day for {key} v1)");
}
