//! Naming a version only if what was read for its uploads is what it was stored with: the MD5s kept
//! with them, against its etag.

use super::backup::*;
use super::*;

async fn store(tag: &str) -> (PathBuf, ObjectStore) {
    let dir = root(tag);
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    (dir, s)
}

async fn put(s: &ObjectStore, key: &str, body: &[u8]) {
    s.put_object("bkt", key, body, "text/plain", None)
        .await
        .unwrap();
}

/// Record segment `n` of `j` as sent under file `file`, read with MD5 `md5`.
async fn sent_as(s: &ObjectStore, j: &BackupJob, n: usize, file: &str, md5: [u8; 16]) {
    let seg = &j.segments[n];
    let sent = SentSegment {
        file_id: file.into(),
        ..sent_for(seg)
    };
    s.begin_segment_send(j, &seg.id, file, 99).await.unwrap();
    s.finish_segment_send(&seg.id, &sent, md5).await.unwrap();
}

/// A version read otherwise than it was stored isn't named: the older one stays, the live one stays
/// queued with its uploads, and a reopen changes nothing of it. Those let go of go to the outbox
/// once, and the version sent again is named.
#[tokio::test]
async fn a_version_read_wrong_is_not_named() {
    let (dir, s) = store("bk-altered").await;
    put(&s, "k", b"one").await;
    send(&s, "bkt", "k").await;
    put(&s, "k", b"two").await;
    let j = job(&s, "bkt", "k").await;
    let older = sent_change(&s, "bkt", "k");
    sent_as(&s, &j, 0, "wrong", [7; 16]).await;
    drop(s);
    let s = ObjectStore::open(&dir).unwrap();
    for _ in 0..2 {
        assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Altered);
        assert_eq!(sent_change(&s, "bkt", "k"), older);
        assert!(outbox(&s).await.is_empty());
        assert_backup_exact(&s);
    }
    let again = job(&s, "bkt", "k").await;
    assert_eq!(again.md5s, [Some([7; 16])]);
    assert_eq!(again.holds(), Some(false));

    for _ in 0..2 {
        s.discard_uploads(&again, &again.uploaded).await.unwrap();
        assert_eq!(outbox(&s).await.len(), 1);
    }
    let again = job(&s, "bkt", "k").await;
    assert!(again.uploaded.is_empty() && again.md5s == [None]);
    let right = md5(&s, &again.segments[0]).await;
    sent_as(&s, &again, 0, "right", right).await;
    assert_eq!(s.mark_sent(&again).await.unwrap(), MarkOutcome::Named);
    // Nothing of a named version is let go of.
    let named = [again.segments[0].id.clone()];
    s.discard_uploads(&again, &named).await.unwrap();
    assert_backup_exact(&s);
    let view = s.backup_snapshot(&dir.join("copy.redb")).await.unwrap();
    assert_eq!((view.named_files, view.unchecked_files), (1, 0));
}

/// A version replaced meanwhile isn't named either if it was read wrong; one no longer nameable is
/// stale whatever was read.
#[tokio::test]
async fn a_replaced_version_read_wrong_is_not_named() {
    let (_dir, s) = store("bk-altered-over").await;
    put(&s, "k", b"one").await;
    let j = job(&s, "bkt", "k").await;
    sent_as(&s, &j, 0, "wrong", [7; 16]).await;
    put(&s, "k", b"two").await;
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Altered);
    assert_eq!(s.release_job(&j).await.unwrap(), 1);
    assert!(!s.note_altered(&j, 5).await.unwrap(), "not live");

    put(&s, "gone", b"one").await;
    let j = job(&s, "bkt", "gone").await;
    sent_as(&s, &j, 0, "wrong2", [7; 16]).await;
    s.delete_object("bkt", "gone").await.unwrap();
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Stale);
    assert_eq!(outbox(&s).await.len(), 2);
    assert_backup_exact(&s);
}

/// Where the etag or the uploads' rows can't tell, the version is named and never called checked.
#[tokio::test]
async fn what_cannot_be_checked_is_named_unchecked() {
    let (dir, s) = store("bk-unchecked").await;
    for k in ["etag", "row", "empty"] {
        put(&s, k, if k == "empty" { b"" } else { b"body" }).await;
    }
    let mut j = job(&s, "bkt", "etag").await;
    upload(&s, &j).await;
    j.meta.etag = format!("{}-3", j.meta.etag);
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::NamedUnchecked);
    let j = job(&s, "bkt", "row").await;
    upload(&s, &j).await;
    s.inner.index.forget_md5s().unwrap();
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::NamedUnchecked);
    assert_eq!(send(&s, "bkt", "empty").await, MarkOutcome::Named);
    let view = s.backup_snapshot(&dir.join("copy.redb")).await.unwrap();
    assert_eq!((view.named_files, view.unchecked_files), (3, 2));
    for etag in ["", "-1", "opaque", "opaque-1"] {
        let mut meta = j.meta.clone();
        meta.etag = etag.into();
        assert_eq!(meta.holds(&[[7; 16]]), None, "{etag:?}");
    }
}

/// The mark says which it was, and is one like any other: one count, one schedule, gone with a
/// change or a good read.
#[tokio::test]
async fn an_altered_mark_is_told_from_an_unreadable_one() {
    let (_dir, s) = store("bk-altered-mark").await;
    for k in ["a", "b"] {
        put(&s, k, b"body").await;
    }
    let (a, b) = (job(&s, "bkt", "a").await, job(&s, "bkt", "b").await);
    assert!(s.note_altered(&a, 100).await.unwrap());
    assert!(s.note_unreadable(&b, Some(200)).await.unwrap());
    let seen = async || {
        let page = s.waiting_page(None, 9).await.unwrap();
        let o = s.overdue_files(|_| false, 0).await.unwrap();
        let files: Vec<_> = page
            .files
            .iter()
            .map(|f| (f.unreadable, f.altered))
            .collect();
        assert_backup_exact(&s);
        (files, o.unreadable, o.altered)
    };
    assert_eq!(seen().await, (vec![(true, true), (true, false)], 1, 1));
    assert_eq!(s.waiting_files().await.unwrap().unreadable, 2);
    assert_eq!(s.unreadable_tried(1, 999).await.unwrap(), Some(100));
    assert!(s.note_unreadable(&a, Some(300)).await.unwrap());
    assert_eq!(seen().await, (vec![(true, false); 2], 2, 0));
    assert!(s.note_altered(&a, 400).await.unwrap());
    assert!(s.note_unreadable(&a, None).await.unwrap());
    assert!(s.note_altered(&b, 400).await.unwrap());
    put(&s, "b", b"new").await;
    assert_eq!(seen().await, (vec![(false, false); 2], 0, 0));
}

/// The stream gives the bytes and their MD5, or fails once the last segment unread shows them to be
/// others: a reader at the end of any other segment is told nothing yet.
#[tokio::test]
async fn a_checked_source_ends_with_its_verdict() {
    let (_dir, s) = store("bk-checked-source").await;
    let part = vec![1u8; 5 * 1024 * 1024];
    let up = s.create_multipart("bkt", "two", "x/y", None).await.unwrap();
    for (n, body) in [(1, &part[..]), (2, b"tail")] {
        s.upload_part("bkt", &up, n, body, None).await.unwrap();
    }
    s.complete_multipart("bkt", "two", &up, &[1, 2])
        .await
        .unwrap();
    let mut j = job(&s, "bkt", "two").await;
    assert_eq!(j.holds(), None);
    let (src, read) = s.checked_source(&j, 0).await.unwrap();
    let chunks: Vec<_> = src.try_collect().await.unwrap();
    assert!(chunks.concat() == part);
    let first = read.await.unwrap();
    assert_eq!(first, md5(&s, &j.segments[0]).await);
    for (md5, good) in [(first, true), ([7; 16], false)] {
        j.md5s[0] = Some(md5);
        let (src, read) = s.checked_source(&j, 1).await.unwrap();
        let end = src.try_collect::<Vec<_>>().await;
        assert_eq!(end.is_ok(), good);
        assert_eq!(read.await.is_ok(), good);
        if let Err(e) = end {
            assert!(Altered::is(&e));
        }
    }
    assert!(!Altered::is(&std::io::Error::other("something else")));
}
