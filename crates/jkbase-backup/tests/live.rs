//! A whole copy, end to end against a real bucket: seal and send two files, check them,
//! write the record and a control store, then bring everything back with only the recovery
//! identity. Ignored by default; it needs the same `JKBASE_S3_LIVE_*` variables as
//! `jkbase-s3`'s live test (a throwaway, versioned, Object-Lock bucket; made-up data only).
//!
//! ```text
//! cargo test -p jkbase-backup --test live -- --ignored
//! ```

use jkbase_backup::{
    CopyRecord, CopySchedule, FileRole, ItemId, Sender, fetch_control_store, fetch_envelope,
    fetch_file, record,
};
use jkbase_s3::{S3Client, S3Config, StorageClass};
use jkbase_seal::{DataKey, Encoding, Identity};

fn env(k: &str) -> String {
    std::env::var(format!("JKBASE_S3_LIVE_{k}"))
        .unwrap_or_else(|_| panic!("set JKBASE_S3_LIVE_{k}"))
}

fn host() -> S3Client {
    S3Client::new(S3Config {
        endpoint: env("ENDPOINT"),
        region: env("REGION"),
        bucket: env("BUCKET"),
        access_key: env("HOST_ACCESS"),
        secret_key: env("HOST_SECRET"),
        allow_http: false,
        forbid_host: None,
    })
    .unwrap()
}

#[tokio::test]
#[ignore = "needs a live bucket"]
async fn a_copy_comes_back_with_only_the_recovery_key() {
    let dir = tempfile::tempdir().unwrap();
    let (keeper, recovery) = (Identity::generate(), Identity::generate());
    let sender = Sender::new(
        host(),
        vec![keeper.to_public(), recovery.to_public()],
        StorageClass::InfrequentAccess,
        dir.path().to_path_buf(),
    )
    .unwrap();
    let data_key = DataKey::generate();

    let db: Vec<u8> = (0..3_000_000u32).map(|i| (i % 97) as u8).collect();
    let wal: Vec<u8> = (0..70_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    std::fs::write(dir.path().join("db"), &db).unwrap();
    std::fs::write(dir.path().join("wal"), &wal).unwrap();
    let main = sender
        .send_file(
            &data_key,
            &dir.path().join("db"),
            Encoding::Zstd,
            FileRole::Main,
        )
        .await
        .unwrap();
    let part = sender
        .send_file(
            &data_key,
            &dir.path().join("wal"),
            Encoding::None,
            FileRole::Part,
        )
        .await
        .unwrap();
    let files = vec![main, part];
    assert!(sender.check_present(&files).await.unwrap().is_empty());
    // A version that isn't there is reported, not assumed.
    let mut missing = files[1].clone();
    missing.sealed_size += 1;
    assert_eq!(
        sender
            .check_present(std::slice::from_ref(&missing))
            .await
            .unwrap()
            .len(),
        1
    );

    let r = CopyRecord::new_files(
        ItemId::random(),
        1,
        CopySchedule::Nightly,
        1_800_000_000,
        files,
    );
    let (rec_name, rec_put) = sender.send_record(&r).await.unwrap();

    std::fs::write(dir.path().join("control"), b"made-up control store").unwrap();
    let cs = sender
        .send_control_store(&dir.path().join("control"))
        .await
        .unwrap();

    // The restore side: nothing but the bucket and the recovery identity.
    let s3 = host();
    let back = record::open_record(
        &recovery,
        &fetch_envelope(&s3, &rec_name, &rec_put.version_id)
            .await
            .unwrap(),
    )
    .unwrap();
    for (f, want) in back.files.iter().zip([&db, &wal]) {
        let dst = dir.path().join(format!("restored-{}", f.id.to_hex()));
        fetch_file(&s3, f, dir.path(), &dst).await.unwrap();
        assert!(&std::fs::read(&dst).unwrap() == want);
    }
    let dst = dir.path().join("control-restored");
    fetch_control_store(
        &s3,
        &cs.version_id,
        cs.size,
        1 << 20,
        recovery,
        dir.path(),
        &dst,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), b"made-up control store");
}
