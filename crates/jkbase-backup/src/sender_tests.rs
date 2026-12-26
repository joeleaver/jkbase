//! Sending against the in-memory provider: streams, part lists, and one sender per bucket.

use super::*;
use crate::fake_s3::{Provider, client};
use crate::part_list::fetch_part_list;
use bytes_stream::chunks;
use std::sync::Arc;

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
            .send_stream(
                &key,
                ObjectId::random(),
                src,
                data.len() as u64,
                enc,
                FileRole::Part,
            )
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
                ObjectId::random(),
                chunks(sample(len), 100),
                stated,
                Encoding::None,
                FileRole::Part,
            )
            .await;
        assert!(
            matches!(r, Err(Error::Source(_))),
            "{len} bytes sent as {stated}"
        );
    }
    // And a failing source fails the send.
    let broken = tokio_util::io::StreamReader::new(futures_util::stream::iter(vec![
        Ok(axum::body::Bytes::from_static(b"abc")),
        Err(std::io::Error::other("segment reclaimed")),
    ]));
    let r = s
        .send_stream(
            &key,
            ObjectId::random(),
            broken,
            10,
            Encoding::Zstd,
            FileRole::Part,
        )
        .await;
    assert!(matches!(r, Err(Error::Source(e)) if e.to_string().contains("reclaimed")));
    assert!(provider.puts.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    // A work dir that can't be written to is not the source's fault.
    std::fs::remove_dir(dir.path()).unwrap();
    let r = s
        .send_stream(
            &key,
            ObjectId::random(),
            chunks(sample(10), 10),
            10,
            Encoding::None,
            FileRole::Part,
        )
        .await;
    assert!(matches!(r, Err(Error::Io(_))));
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
            .send_stream(
                &key,
                ObjectId::random(),
                chunks(data, 333),
                n,
                Encoding::None,
                FileRole::Part,
            )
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
            ObjectId::random(),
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
            ObjectId::random(),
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

/// A send whose reply was lost is found again by its id: the same bytes under the same id
/// verify as the file a record would name; other bytes of the same length, a version that
/// isn't there, and an id never sent don't. Verifying uploads nothing.
#[tokio::test]
async fn a_lost_reply_is_verified_against_the_bytes_only() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, url) = Provider::serve().await;
    let (s, _) = sender(client(&url, "b"), StorageClass::Standard, dir.path());
    let key = DataKey::generate();
    let (id, data) = (ObjectId::random(), sample(200_000));
    let n = data.len() as u64;
    let sent = s
        .send_stream(
            &key,
            id,
            chunks(data.clone(), 4096),
            n,
            Encoding::None,
            FileRole::Part,
        )
        .await
        .unwrap();
    let verify = |src: Vec<u8>, id: ObjectId, version: &'static str| {
        let s = &s;
        let key = &key;
        async move {
            s.verify_stream(
                key,
                id,
                version,
                chunks(src, 999),
                n,
                Encoding::None,
                FileRole::Part,
            )
            .await
            .unwrap()
        }
    };
    let found = verify(data.clone(), id, "v1").await.expect("the file sent");
    assert_eq!(
        (
            &found.version_id,
            found.sealed_size,
            &found.sealed_sha256,
            &found.data_sha256
        ),
        (
            &sent.version_id,
            sent.sealed_size,
            &sent.sealed_sha256,
            &sent.data_sha256
        )
    );
    assert!(found.key == sent.key);
    let mut other = data.clone();
    other[100_000] ^= 1;
    assert!(verify(other, id, "v1").await.is_none(), "other bytes");
    assert!(
        verify(data.clone(), id, "v7").await.is_none(),
        "no such version"
    );
    assert!(
        verify(data, ObjectId::random(), "v1").await.is_none(),
        "never sent"
    );
    assert_eq!(provider.puts.lock().unwrap().len(), 1);
    // Only the scratch the checks used is gone: nothing is left in the work dir.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// The listing check finds exactly the files the provider doesn't hold at their named version
/// and size, over many pages, with no `HEAD`: one gone, one at another version, one of another
/// size, one in the other bucket. The rest, and a repeat of one, pass.
#[tokio::test]
async fn the_listing_check_finds_exactly_what_is_missing() {
    use std::sync::atomic::Ordering::SeqCst;
    let dir = tempfile::tempdir().unwrap();
    let (provider, url) = Provider::serve().await;
    provider.page.store(3, SeqCst);
    let (nightly, _) = sender(client(&url, "n"), StorageClass::Standard, dir.path());
    let (hourly, _) = sender(client(&url, "h"), StorageClass::Standard, dir.path());
    let key = DataKey::generate();
    let mut files = Vec::new();
    for i in 0..40 {
        let s = if i == 7 { &hourly } else { &nightly };
        let f = s
            .send_stream(
                &key,
                ObjectId::random(),
                chunks(sample(i + 1), 4),
                (i + 1) as u64,
                Encoding::None,
                FileRole::Part,
            )
            .await
            .unwrap();
        files.push(f);
    }
    assert!(nightly.check_listed(&files[..7]).await.unwrap().is_empty());
    let gone = names::object(&files[3].id);
    provider.puts.lock().unwrap().retain(|p| p.key != gone);
    files[11].version_id = "v-other".into();
    files[20].sealed_size += 1;
    let mut asked = files.clone();
    asked.push(files[30].clone());
    let missing: Vec<usize> = nightly
        .check_listed(&asked)
        .await
        .unwrap()
        .into_iter()
        .map(|f| files.iter().position(|g| g.id == f.id).unwrap())
        .collect();
    assert_eq!(missing, [3, 7, 11, 20]);
    assert_eq!(provider.heads.load(SeqCst), 0, "no HEAD");
    assert!(provider.lists.load(SeqCst) > 1, "more than one page");
    assert!(nightly.check_listed(&[]).await.unwrap().is_empty());
}

/// Every byte the sender reads of this disk is counted against its limit, whatever it sends: the
/// source once, the sealed file for its digests and again as it goes out, and to check an upload
/// the source, the download as it is written, and as it is read. A reader left out fails this.
#[tokio::test]
async fn whatever_is_read_to_be_sent_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (_provider, url) = Provider::serve().await;
    let (s, _) = sender(client(&url, "b"), StorageClass::Standard, work.path());
    let limit = ReadLimit::bytes_per_sec(1 << 40);
    let s = s.with_read_limit(limit.clone());
    let key = DataKey::generate();
    let data = sample(700_000);
    let n = data.len() as u64;
    let src = dir.path().join("src");
    std::fs::write(&src, &data).unwrap();
    let mut before = 0;
    let mut counted = || limit.taken() - std::mem::replace(&mut before, limit.taken());

    let f = s.send_file(&key, &src, Encoding::Zstd, FileRole::Main);
    assert_eq!(f.await.unwrap().sealed_size * 2 + n, counted(), "a file");
    let sha = hex(&Sha256::digest(&data));
    let f = s.send_known_file(&key, &src, &sha, Encoding::Zstd, FileRole::Main);
    assert_eq!(f.await.unwrap().sealed_size * 2 + n, counted(), "a tar");

    let id = ObjectId::random();
    let stream = || chunks(data.clone(), 4096);
    let f = s
        .send_stream(&key, id, stream(), n, Encoding::None, FileRole::Part)
        .await
        .unwrap();
    assert_eq!(f.sealed_size * 2 + n, counted(), "a segment");
    let (enc, role) = (Encoding::None, FileRole::Part);
    let again = s.verify_stream(&key, id, "v3", stream(), n, enc, role);
    assert!(again.await.unwrap().is_some());
    assert_eq!(f.sealed_size * 2 + n, counted(), "a check of it");

    let list = s.send_part_list(&key, vec![f]).await.unwrap();
    assert_eq!(list.sealed_size * 2, counted(), "a part list");
    let put = s.send_control_store(&src).await.unwrap();
    assert_eq!(put.size * 2 + n, counted(), "the control store");
}

/// A send dropped while it waits its turn lets go of its source at once, not when the limit would
/// have let it read to the end.
#[tokio::test]
async fn a_dropped_send_ends_its_read() {
    struct Pinned(#[allow(dead_code)] std::sync::Arc<()>);
    impl tokio::io::AsyncRead for Pinned {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            buf.initialize_unfilled();
            buf.advance(buf.remaining());
            std::task::Poll::Ready(Ok(()))
        }
    }
    let work = tempfile::tempdir().unwrap();
    let (_provider, url) = Provider::serve().await;
    let (s, _) = sender(client(&url, "b"), StorageClass::Standard, work.path());
    let s = s.with_read_limit(ReadLimit::bytes_per_sec(1_000_000));
    let (key, pin) = (DataKey::generate(), std::sync::Arc::new(()));
    let send = s.send_stream(
        &key,
        ObjectId::random(),
        Pinned(pin.clone()),
        1 << 40,
        Encoding::None,
        FileRole::Part,
    );
    let short = std::time::Duration::from_millis(300);
    assert!(tokio::time::timeout(short, send).await.is_err());
    let let_go = async {
        while std::sync::Arc::strong_count(&pin) > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    let soon = std::time::Duration::from_secs(10);
    tokio::time::timeout(soon, let_go).await.expect("let go of");
    assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
}

/// Sent, checked and fetched by a lowest-priority thread: its files are made, written and removed
/// at normal priority.
#[test]
fn a_lowered_threads_scratch_files_are_not_idle() {
    use jkbase_pace::scratch::{Op, noted};
    let lane = || {
        jkbase_pace::priority::lower_this_thread().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1) // so that the thread asked is the one that wrote
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let (_provider, url) = Provider::serve().await;
            let (s, _) = sender(client(&url, "b"), StorageClass::Standard, dir.path());
            let key = DataKey::generate();
            let src = dir.path().join("src");
            std::fs::write(&src, sample(100_000)).unwrap();
            let seen = async |what: &str| {
                let mut ops = tokio::task::spawn_blocking(noted).await.unwrap();
                ops.extend(noted());
                assert!(ops.iter().all(|(_, idle)| !idle), "{what}: {ops:?}");
                for op in [Op::Create, Op::Write] {
                    assert!(ops.iter().any(|(o, _)| *o == op), "{what}: {op:?}");
                }
            };
            let f = s.send_file(&key, &src, Encoding::Zstd, FileRole::Part);
            let f = f.await.unwrap();
            seen("a file").await;
            s.send_control_store(&src).await.unwrap();
            seen("the control store").await;
            let list = s.send_part_list(&key, vec![f]).await.unwrap();
            seen("a part list").await;
            fetch_part_list(&client(&url, "b"), &list, dir.path())
                .await
                .unwrap();
            seen("a part list fetched").await;
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        });
    };
    std::thread::spawn(lane).join().unwrap();
}

/// A sealed source is let go of before anything is sent, its temp file only when dropped, and sent
/// twice it is two versions of one name, each opening to the source.
#[tokio::test]
async fn a_sealed_source_is_sent_apart_from_its_reading() {
    struct Held(std::io::Cursor<Vec<u8>>, #[allow(dead_code)] Arc<()>);
    impl Read for Held {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let (provider, url) = Provider::serve().await;
    let (s, _) = sender(client(&url, "b"), StorageClass::Standard, &work);
    let limit = ReadLimit::bytes_per_sec(1 << 40);
    let s = s.with_read_limit(limit.clone());
    let (key, data, held) = (DataKey::generate(), sample(300_000), Arc::new(()));
    let src = Held(std::io::Cursor::new(data.clone()), held.clone());
    let len = data.len() as u64;
    let sealed = s.seal_source(&key, src, len, Encoding::Zstd).await.unwrap();
    assert_eq!(Arc::strong_count(&held), 1, "the source is let go of");
    assert_eq!(limit.taken(), 0, "the source's pace is its own");
    assert!(provider.puts.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 1);

    let first = s.send_sealed(&sealed, FileRole::Main).await.unwrap();
    let again = s.send_sealed(&sealed, FileRole::Main).await.unwrap();
    assert_eq!(first.id, again.id);
    assert_ne!(first.version_id, again.version_id);
    for (n, f) in [&first, &again].into_iter().enumerate() {
        f.validate().unwrap();
        assert_eq!(f.data_size, len);
        let dst = dir.path().join(format!("back-{n}"));
        fetch_file(&client(&url, "b"), f, &work, &dst)
            .await
            .unwrap();
        assert_eq!(std::fs::read(dst).unwrap(), data);
    }
    drop(sealed);
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);

    // One of another length is the source's fault, and leaves nothing.
    for stated in [len - 1, len + 1] {
        let src = std::io::Cursor::new(data.clone());
        let r = s.seal_source(&key, src, stated, Encoding::Zstd).await;
        assert!(matches!(r, Err(Error::Source(_))), "stated as {stated}");
    }
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);
    assert_eq!(provider.puts.lock().unwrap().len(), 2);
}
