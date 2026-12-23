use super::*;
use crate::record::{open_record, open_retire_note, seal_record, seal_retire_note};
use crate::testutil::sealed;
use crate::{CopyRecord, CopySchedule, ItemId, ItemKind, RetireNote};

fn sample(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 7) as u8).collect()
}

#[test]
fn files_round_trip_compressed_and_raw() {
    let dir = tempfile::tempdir().unwrap();
    let data = sample(300_000);
    for enc in [Encoding::Zstd, Encoding::None] {
        let (tmp, f) = sealed(dir.path(), &data, enc);
        if enc == Encoding::Zstd {
            assert!(
                f.sealed_size < data.len() as u64 / 10,
                "repetitive data compresses"
            );
        }
        let dst = dir.path().join(format!("out-{enc:?}"));
        open_local(&f, tmp.path(), &dst).unwrap();
        assert!(std::fs::read(&dst).unwrap() == data);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn anything_unlike_the_record_leaves_no_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let (tmp, f) = sealed(dir.path(), &sample(100_000), Encoding::Zstd);
    let dst = dir.path().join("out");

    // Bytes changed at the provider: caught by the record's hash before any decryption.
    let mut bytes = std::fs::read(tmp.path()).unwrap();
    bytes[30] ^= 1;
    let bad = dir.path().join("bad");
    std::fs::write(&bad, &bytes).unwrap();
    assert!(matches!(
        open_local(&f, &bad, &dst),
        Err(Error::Mismatch { .. })
    ));

    // A record with another file's key.
    let mut wrong_key = f.clone();
    wrong_key.key = DataKey::generate().object_key(&f.id);
    assert!(matches!(
        open_local(&wrong_key, tmp.path(), &dst),
        Err(Error::Seal(jkbase_seal::SealError::Auth))
    ));

    // A record lying about the encoding: the header is authenticated, so it can't open.
    let mut wrong_enc = f.clone();
    wrong_enc.encoding = Encoding::None;
    assert!(open_local(&wrong_enc, tmp.path(), &dst).is_err());

    // A record lying about the inner size.
    let mut wrong_size = f.clone();
    wrong_size.inner_size += 1;
    assert!(matches!(
        open_local(&wrong_size, tmp.path(), &dst),
        Err(Error::Mismatch { .. })
    ));
    // A record lying about the data: wrong hash, or a smaller size than the data has. The
    // short size is the zstd-bomb case: writing stops at the record's size.
    let mut wrong_data = f.clone();
    wrong_data.data_sha256 = "0".repeat(64);
    assert!(matches!(
        open_local(&wrong_data, tmp.path(), &dst),
        Err(Error::Mismatch { .. })
    ));
    let mut short = f.clone();
    short.data_size -= 1;
    assert!(open_local(&short, tmp.path(), &dst).is_err());
    let mut long = f.clone();
    long.data_size += 1;
    assert!(matches!(
        open_local(&long, tmp.path(), &dst),
        Err(Error::Mismatch { .. })
    ));
    assert!(!dst.exists());
    // Nothing but the inputs (the sealed file and its tampered copy) remains: every temp
    // file was cleaned up.
    let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(left.len(), 2, "{left:?}");

    // And a good open never replaces an existing file.
    std::fs::write(&dst, b"keep").unwrap();
    assert!(open_local(&f, tmp.path(), &dst).is_err());
    assert_eq!(std::fs::read(&dst).unwrap(), b"keep");
}

#[test]
fn control_store_opens_with_either_key_only() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("control.redb");
    std::fs::write(&src, sample(200_000)).unwrap();
    let (keeper, recovery) = (Identity::generate(), Identity::generate());
    let tmp = seal_control_store_local(
        &[&keeper.to_public(), &recovery.to_public()],
        &src,
        dir.path(),
    )
    .unwrap();
    for (i, who) in [&keeper, &recovery].into_iter().enumerate() {
        let dst = dir.path().join(format!("restored-{i}"));
        open_control_store_local(who, tmp.path(), 1 << 20, &dst).unwrap();
        assert!(std::fs::read(&dst).unwrap() == std::fs::read(&src).unwrap());
    }
    let dst = dir.path().join("stranger");
    assert!(open_control_store_local(&Identity::generate(), tmp.path(), 1 << 20, &dst).is_err());
    assert!(!dst.exists());
    // An opened store bigger than the caller's bound stops at the bound.
    let dst = dir.path().join("too-big");
    assert!(open_control_store_local(&recovery, tmp.path(), 100_000, &dst).is_err());
    assert!(!dst.exists());
}

/// The plaintext lands beside `dst`, never in the download scratch, so a restore across
/// filesystems (scratch on tmpfs, `dst` on disk) links rather than failing with EXDEV. The
/// scratch is made read-only, so any write there fails the open.
#[test]
fn the_plaintext_is_written_beside_its_destination() {
    use std::os::unix::fs::PermissionsExt;
    let (work, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (tmp, f) = sealed(work.path(), &sample(1000), Encoding::Zstd);
    let keeper = Identity::generate();
    let src = work.path().join("control.redb");
    std::fs::write(&src, sample(5000)).unwrap();
    let cs = seal_control_store_local(&[&keeper.to_public()], &src, work.path()).unwrap();
    let mode = |m| std::fs::set_permissions(work.path(), std::fs::Permissions::from_mode(m));
    mode(0o500).unwrap();
    // Root ignores directory modes; then this test would prove nothing.
    let probe = std::fs::File::create(work.path().join("probe")).is_err();
    let file = open_local(&f, tmp.path(), &out.path().join("db.tar"));
    let store = open_control_store_local(&keeper, cs.path(), 1 << 20, &out.path().join("cs"));
    mode(0o700).unwrap();
    assert!(
        probe,
        "the scratch dir must be read-only for this test (not root)"
    );
    file.unwrap();
    store.unwrap();
    assert_eq!(
        std::fs::read(out.path().join("db.tar")).unwrap(),
        sample(1000)
    );
    assert_eq!(std::fs::read(out.path().join("cs")).unwrap(), sample(5000));
    assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 2);
}

/// A tiny zstd stream that inflates enormously stops at the record's size, having written
/// no more than that.
#[test]
fn a_decompression_bomb_stops_at_the_record_size() {
    let (work, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (tmp, mut f) = sealed(work.path(), &vec![0u8; 64 << 20], Encoding::Zstd);
    assert!(f.sealed_size < 1 << 20);
    f.data_size = 1 << 20;
    let dst = out.path().join("bomb");
    // Stopped by the cap while writing, not by the size check after writing it all.
    let err = open_local(&f, tmp.path(), &dst).unwrap_err();
    assert!(
        err.to_string().contains("more data than the record names"),
        "{err}"
    );
    assert!(!dst.exists());
    // The failed open's temp file was removed, and nothing beside `dst` was left behind.
    assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 0);
}

fn record_with(files: Vec<FileRef>) -> CopyRecord {
    CopyRecord::new_files(
        ItemId::random(),
        7,
        CopySchedule::Nightly,
        1_800_000_000,
        files,
    )
}

#[test]
fn records_round_trip_to_both_keys_and_nobody_else() {
    let dir = tempfile::tempdir().unwrap();
    let (_m, main) = sealed(dir.path(), b"index", Encoding::Zstd);
    let (_p, mut part) = sealed(dir.path(), b"segment", Encoding::None);
    part.role = FileRole::Part;
    let r = record_with(vec![main.clone(), part]);
    let (keeper, recovery) = (Identity::generate(), Identity::generate());
    let env = seal_record(&[&keeper.to_public(), &recovery.to_public()], &r).unwrap();
    for who in [&keeper, &recovery] {
        let back = open_record(who, &env).unwrap();
        assert_eq!(back.item, r.item);
        assert_eq!(back.kind, ItemKind::Files);
        assert_eq!(back.files.len(), 2);
        assert_eq!(back.main().unwrap().id, main.id);
        assert!(back.main().unwrap().key == main.key);
        assert_eq!(back.main().unwrap().encoding, Encoding::Zstd);
    }
    assert!(open_record(&Identity::generate(), &env).is_err());

    let note = RetireNote::new(r.item, 1_800_000_100);
    let env = seal_retire_note(&[&keeper.to_public(), &recovery.to_public()], &note).unwrap();
    assert_eq!(open_retire_note(&recovery, &env).unwrap(), note);
    // A note is not a record, and vice versa.
    assert!(open_record(&keeper, &env).is_err());
}

#[test]
fn records_no_honest_server_writes_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (_m, main) = sealed(dir.path(), b"db", Encoding::Zstd);
    let mut cases: Vec<(&str, Vec<FileRef>)> = vec![("no files", vec![])];
    let mut two_mains = main.clone();
    two_mains.id = ObjectId::random();
    cases.push(("two mains", vec![main.clone(), two_mains]));
    let mut dup = main.clone();
    dup.role = FileRole::Part;
    cases.push(("named twice", vec![main.clone(), dup]));
    for (what, edit) in [
        (
            "null version",
            (|f: &mut FileRef| f.version_id = "null".into()) as fn(&mut FileRef),
        ),
        ("empty version", |f| f.version_id.clear()),
        ("upper-case sha", |f| {
            f.sealed_sha256 = f.sealed_sha256.to_uppercase()
        }),
        ("short sha", |f| f.sealed_sha256.truncate(10)),
        ("short data sha", |f| f.data_sha256.truncate(10)),
        ("long version", |f| f.version_id = "v".repeat(1025)),
        ("version with a space", |f| f.version_id = "a b".into()),
        ("sizes disagree", |f| f.inner_size += 1),
        ("impossible sealed size", |f| f.sealed_size = 3),
    ] {
        let mut f = main.clone();
        edit(&mut f);
        cases.push((what, vec![f]));
    }
    let keeper = Identity::generate();
    for (what, files) in cases {
        let r = record_with(files);
        assert!(r.validate().is_err(), "{what} accepted");
        assert!(
            seal_record(&[&keeper.to_public()], &r).is_err(),
            "{what} sealed"
        );
        // Even if a hostile writer seals it anyway, opening refuses it.
        let raw = envelope::seal(&[&keeper.to_public()], &serde_json::to_vec(&r).unwrap()).unwrap();
        assert!(open_record(&keeper, &raw).is_err(), "{what} opened");
    }
    // A database is one file.
    let (_p, mut part) = sealed(dir.path(), b"wal", Encoding::None);
    part.role = FileRole::Part;
    let mut db = record_with(vec![main.clone(), part]);
    db.kind = ItemKind::Database;
    db.index_seq = None;
    assert!(db.validate().is_err());
    // An uncompressed file's data is exactly what's inside the seal.
    let (_r, mut raw_f) = sealed(dir.path(), b"raw", Encoding::None);
    raw_f.data_size += 1;
    assert!(record_with(vec![raw_f]).validate().is_err());

    // Unknown format versions, unknown fields and junk ids fail too.
    let mut v = serde_json::to_value(record_with(vec![main])).unwrap();
    let mut extra = v.clone();
    extra["retired_unix"] = 1.into();
    let raw = envelope::seal(&[&keeper.to_public()], &serde_json::to_vec(&extra).unwrap()).unwrap();
    assert!(
        open_record(&keeper, &raw).is_err(),
        "record with a note's field"
    );
    v["files"][0]["id"] = "+f".repeat(16).into();
    let raw = envelope::seal(&[&keeper.to_public()], &serde_json::to_vec(&v).unwrap()).unwrap();
    assert!(open_record(&keeper, &raw).is_err());
    v["format"] = 2.into();
    let raw = envelope::seal(&[&keeper.to_public()], &serde_json::to_vec(&v).unwrap()).unwrap();
    assert!(open_record(&keeper, &raw).is_err());
}

#[test]
fn debug_output_never_shows_file_keys() {
    let dir = tempfile::tempdir().unwrap();
    let (_t, f) = sealed(dir.path(), b"x", Encoding::None);
    let r = record_with(vec![f.clone()]);
    let shown = format!("{r:?}");
    assert!(!shown.contains(f.key.to_secret_base64().as_str()));
}

/// A verdict on a copy may rest only on its bytes: a full disk or a provider that is down must
/// never make the keeper call a good copy bad.
#[test]
fn only_wrong_bytes_are_the_copys_fault() {
    let dir = tempfile::tempdir().unwrap();
    let (tmp, f) = sealed(dir.path(), &sample(100_000), Encoding::Zstd);
    let dst = dir.path().join("out");
    let fault = |f: &FileRef, src: &Path| open_local(f, src, &dst).unwrap_err().is_copy_fault();
    let bad = dir.path().join("bad");
    std::fs::write(&bad, vec![0; f.sealed_size as usize]).unwrap();
    assert!(fault(&f, &bad));
    let mut wrong_key = f.clone();
    wrong_key.key = DataKey::generate().object_key(&f.id);
    assert!(fault(&wrong_key, tmp.path()));
    // Sealed as it should be, but what is inside isn't zstd.
    let (junk, mut not_zstd) = sealed(dir.path(), b"not a zstd frame", Encoding::None);
    not_zstd.encoding = Encoding::Zstd;
    assert!(fault(&not_zstd, junk.path()));

    assert!(!fault(&f, &dir.path().join("not there")));
    // ENOSPC, EIO, EMFILE.
    for errno in [28, 5, 24] {
        let e = || std::io::Error::from_raw_os_error(errno);
        assert!(!Error::Io(e()).is_copy_fault());
        assert!(!Error::Seal(jkbase_seal::SealError::Io(e())).is_copy_fault());
    }
    assert!(!Error::Worker("x".into()).is_copy_fault());
}

#[tokio::test]
async fn verify_file_reads_all_and_leaves_nothing() {
    let (_fake, url) = crate::fake_s3::Provider::serve().await;
    let s3 = crate::fake_s3::client(&url, "b");
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (tmp, mut f) = sealed(dir.path(), &sample(100_000), Encoding::Zstd);
    let bytes = std::fs::read(tmp.path()).unwrap();
    let key = names::object(&f.id);
    let put = |b: Vec<u8>| s3.put_bytes(&key, b.into(), jkbase_s3::StorageClass::Standard);
    let good = put(bytes.clone()).await.unwrap().version_id;
    let mut changed = bytes;
    *changed.last_mut().unwrap() ^= 1;
    let bad = put(changed).await.unwrap().version_id;
    f.version_id = good;
    verify_file(&s3, &f, work.path()).await.unwrap();
    f.version_id = bad;
    let e = verify_file(&s3, &f, work.path()).await.unwrap_err();
    assert!(e.is_copy_fault(), "{e}");
    f.version_id = "none".into();
    let e = verify_file(&s3, &f, work.path()).await.unwrap_err();
    assert!(!e.is_copy_fault(), "{e}");
    assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
}
