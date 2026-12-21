//! Sending against the in-memory provider: streams, part lists, and one sender per bucket.

use super::*;
use crate::fake_s3::{Provider, client};
use crate::part_list::fetch_part_list;
use bytes_stream::chunks;

mod bytes_stream {
    /// `data` as an async reader yielding `chunk`-byte pieces, as an engine segment stream does.
    pub(super) fn chunks(data: Vec<u8>, chunk: usize) -> impl tokio::io::AsyncRead + Unpin {
        let pieces: Vec<std::io::Result<axum::body::Bytes>> = data
            .chunks(chunk)
            .map(|c| Ok(axum::body::Bytes::copy_from_slice(c)))
            .collect();
        tokio_util::io::StreamReader::new(futures_util::stream::iter(pieces))
    }
}

fn sender(s3: S3Client, class: StorageClass, work: &Path) -> (Sender, Identity) {
    let keeper = Identity::generate();
    let s = Sender::new(s3, vec![keeper.to_public()], class, work.to_path_buf()).unwrap();
    (s, keeper)
}

fn sample(n: usize) -> Vec<u8> {
    (0..n as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

#[tokio::test]
async fn a_stream_is_sent_like_a_file_and_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, url) = Provider::serve().await;
    let (s, _) = sender(
        client(&url, "b"),
        StorageClass::InfrequentAccess,
        dir.path(),
    );
    let key = DataKey::generate();
    let data = sample(3_000_000);
    for enc in [Encoding::None, Encoding::Zstd] {
        let src = chunks(data.clone(), 64 << 10);
        let f = s
            .send_stream(&key, src, data.len() as u64, enc, FileRole::Part)
            .await
            .unwrap();
        f.validate().unwrap();
        assert_eq!(
            (f.role, f.encoding, f.data_size),
            (FileRole::Part, enc, 3_000_000)
        );
        assert!(
            s.check_present(std::slice::from_ref(&f))
                .await
                .unwrap()
                .is_empty()
        );
        let dst = dir.path().join(format!("back-{enc:?}"));
        fetch_file(&client(&url, "b"), &f, dir.path(), &dst)
            .await
            .unwrap();
        assert!(std::fs::read(&dst).unwrap() == data);
    }
    assert_eq!(provider.puts.lock().unwrap().len(), 2);
    // Only the fetched plaintexts are left: every sealed temp file was removed.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

/// A segment reclaimed or rewritten mid-read yields other bytes than the caller sized: the
/// send fails and nothing is uploaded.
#[tokio::test]
async fn a_stream_of_the_wrong_length_is_never_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, url) = Provider::serve().await;
    let (s, _) = sender(client(&url, "b"), StorageClass::Standard, dir.path());
    let key = DataKey::generate();
    for (len, stated) in [(1000, 1001), (1001, 1000), (1, 0)] {
        let r = s
            .send_stream(
                &key,
                chunks(sample(len), 100),
                stated,
                Encoding::None,
                FileRole::Part,
            )
            .await;
        assert!(r.is_err(), "{len} bytes sent as {stated}");
    }
    // And a failing source fails the send.
    let broken = tokio_util::io::StreamReader::new(futures_util::stream::iter(vec![
        Ok(axum::body::Bytes::from_static(b"abc")),
        Err(std::io::Error::other("segment reclaimed")),
    ]));
    assert!(
        s.send_stream(&key, broken, 10, Encoding::Zstd, FileRole::Part)
            .await
            .is_err()
    );
    assert!(provider.puts.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn a_part_list_is_sent_under_its_own_key_and_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let (_provider, url) = Provider::serve().await;
    let (s, _) = sender(
        client(&url, "b"),
        StorageClass::InfrequentAccess,
        dir.path(),
    );
    let key = DataKey::generate();
    let mut parts = Vec::new();
    for i in 0..3 {
        let data = sample(1000 + i);
        let n = data.len() as u64;
        let f = s
            .send_stream(&key, chunks(data, 333), n, Encoding::None, FileRole::Part)
            .await
            .unwrap();
        parts.push(f);
    }
    let list = s.send_part_list(&key, parts.clone()).await.unwrap();
    assert_eq!(
        (list.role, list.encoding),
        (FileRole::PartList, Encoding::Zstd)
    );
    assert!(list.key == key.object_key(&list.id));
    let back = fetch_part_list(&client(&url, "b"), &list, dir.path())
        .await
        .unwrap();
    assert_eq!(back.len(), 3);
    assert!(
        back.iter()
            .zip(&parts)
            .all(|(a, b)| a.id == b.id && a.version_id == b.version_id)
    );
    // A list no reader would take is never sent.
    assert!(s.send_part_list(&key, Vec::new()).await.is_err());
    assert!(s.send_part_list(&key, vec![list]).await.is_err());
}

/// The nightly and hourly buckets are two senders: each writes only its own bucket, in its
/// own storage class.
#[tokio::test]
async fn each_sender_writes_its_own_bucket_and_class() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, url) = Provider::serve().await;
    let (nightly, _) = sender(
        client(&url, "nightly"),
        StorageClass::InfrequentAccess,
        dir.path(),
    );
    let (hourly, _) = sender(client(&url, "hourly"), StorageClass::Standard, dir.path());
    assert_eq!((nightly.bucket(), hourly.bucket()), ("nightly", "hourly"));
    let key = DataKey::generate();
    let a = nightly
        .send_stream(
            &key,
            chunks(sample(10), 5),
            10,
            Encoding::None,
            FileRole::Main,
        )
        .await
        .unwrap();
    let b = hourly
        .send_stream(
            &key,
            chunks(sample(10), 5),
            10,
            Encoding::None,
            FileRole::Main,
        )
        .await
        .unwrap();
    {
        let puts = provider.puts.lock().unwrap();
        let seen: Vec<(&str, &str, &str)> = puts
            .iter()
            .map(|p| (p.bucket.as_str(), p.key.as_str(), p.class.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("nightly", names::object(&a.id).as_str(), "STANDARD_IA"),
                ("hourly", names::object(&b.id).as_str(), "STANDARD"),
            ]
        );
    }
    // A file sent to one bucket isn't in the other.
    assert_eq!(
        hourly
            .check_present(std::slice::from_ref(&a))
            .await
            .unwrap()
            .len(),
        1
    );
}
