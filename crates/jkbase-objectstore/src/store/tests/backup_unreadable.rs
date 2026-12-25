//! Files marked unreadable: passed over when asked, still waiting, and marked no longer than the
//! version that couldn't be read is live.

use super::backup::*;
use super::*;

async fn store(tag: &str, keys: &[&str]) -> (PathBuf, ObjectStore) {
    let dir = root(tag);
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    for k in keys {
        put(&s, k).await;
    }
    (dir, s)
}

async fn put(s: &ObjectStore, key: &str) {
    s.put_object("bkt", key, &b"body"[..], "text/plain", None)
        .await
        .unwrap();
}

async fn mark(s: &ObjectStore, key: &str, at: u64) {
    let j = job(s, "bkt", key).await;
    assert!(s.note_unreadable(&j, Some(at)).await.unwrap());
}

async fn unreadable(s: &ObjectStore) -> u64 {
    assert_backup_exact(s);
    let n = s.waiting_files().await.unwrap().unreadable;
    let overdue = s.overdue_files(|_| false, 0).await.unwrap();
    assert_eq!(overdue.unreadable, n, "however few are looked at");
    n
}

/// A mark hides a file from a batch only when asked, takes no room in it, outlives a reopen and
/// moves nothing else.
#[tokio::test]
async fn a_marked_file_waits_on_and_is_passed_over_when_asked() {
    let (dir, s) = store("unread-batch", &["a", "b", "c"]).await;
    let before = s.waiting_files().await.unwrap();
    mark(&s, "a", 100).await;
    mark(&s, "b", 200).await;
    drop(s);
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(unreadable(&s).await, 2);
    let w = s.waiting_files().await.unwrap();
    assert_eq!(WaitingFiles { unreadable: 0, ..w }, before);
    let page = s.waiting_page(None, 9).await.unwrap().files;
    let marks: Vec<_> = page
        .iter()
        .map(|f| (f.key.as_str(), f.unreadable))
        .collect();
    assert_eq!(marks, [("a", true), ("b", true), ("c", false)]);

    let batch = async |limit, past: u64| {
        let jobs = s.next_backup_batch_except(limit, move |t| t > past).await;
        let jobs = jobs.unwrap().into_iter();
        jobs.map(|j| (j.key, j.unreadable_unix)).collect::<Vec<_>>()
    };
    let (a, b, c) = (
        ("a".to_string(), Some(100)),
        ("b".to_string(), Some(200)),
        ("c".to_string(), None),
    );
    assert_eq!(
        batch(1, 0).await,
        std::slice::from_ref(&c),
        "the held take no room"
    );
    assert_eq!(batch(9, 100).await, [a.clone(), c.clone()]);
    assert_eq!(batch(9, 200).await, [a, b, c]);
    assert_eq!(s.next_backup_batch(9).await.unwrap().len(), 3);
}

/// Whatever ends the version, or its wait, ends the mark; a job no longer live marks nothing.
#[tokio::test]
async fn a_mark_ends_with_its_version() {
    let (_dir, s) = store("unread-ends", &["over", "gone", "sent", "slow", "again"]).await;
    let stale = job(&s, "bkt", "over").await;
    for k in ["over", "gone", "sent", "slow", "again"] {
        mark(&s, k, 100).await;
    }
    mark(&s, "over", 150).await;
    assert_eq!(unreadable(&s).await, 5, "marked twice, counted once");
    put(&s, "over").await;
    assert_eq!(unreadable(&s).await, 4);
    assert!(!s.note_unreadable(&stale, Some(200)).await.unwrap());
    assert_eq!(unreadable(&s).await, 4);
    let gone = job(&s, "bkt", "gone").await;
    s.delete_object("bkt", "gone").await.unwrap();
    assert!(!s.note_unreadable(&gone, Some(200)).await.unwrap());
    assert_eq!(unreadable(&s).await, 3);
    let sent = job(&s, "bkt", "sent").await;
    send(&s, "bkt", "sent").await;
    assert!(!s.note_unreadable(&sent, Some(200)).await.unwrap());
    assert_eq!(unreadable(&s).await, 2);
    put_class(&s, "bkt", "slow", b"cold", StorageClass::StandardIa).await;
    assert_eq!(unreadable(&s).await, 1);
    let again = job(&s, "bkt", "again").await;
    assert!(s.note_unreadable(&again, None).await.unwrap());
    assert_eq!(unreadable(&s).await, 0);
    assert_eq!(s.unreadable_tried(1, 1_000).await.unwrap(), None);
}

/// A newer version's mark isn't an older one's to clear by being named.
#[tokio::test]
async fn naming_an_older_version_keeps_the_newer_ones_mark() {
    let (_dir, s) = store("unread-newer", &["k"]).await;
    let old = job(&s, "bkt", "k").await;
    upload(&s, &old).await;
    put(&s, "k").await;
    mark(&s, "k", 100).await;
    assert_eq!(s.mark_sent(&old).await.unwrap(), MarkOutcome::Named);
    assert_eq!(unreadable(&s).await, 1);
}

#[tokio::test]
async fn the_longest_untried_are_found_first() {
    let (_dir, s) = store("unread-tried", &["a", "b", "c", "d"]).await;
    assert_eq!(s.unreadable_tried(1, 1_000).await.unwrap(), None);
    for (k, at) in [("a", 300), ("b", 100), ("c", 200)] {
        mark(&s, k, at).await;
    }
    for (n, want) in [(0, 100), (1, 100), (2, 200), (3, 300), (9, 300)] {
        let got = s.unreadable_tried(n, 1_000).await.unwrap();
        assert_eq!(got, Some(want), "{n}");
    }
    // Tried by a clock that was ahead.
    assert_eq!(s.unreadable_tried(1, 299).await.unwrap(), Some(0));
    assert_eq!(s.unreadable_tried(2, 299).await.unwrap(), Some(100));
}

/// A copy holds no mark: nothing in it waits.
#[tokio::test]
async fn a_copy_of_an_index_with_marks_opens_without_any() {
    let (dir, s) = store("unread-copy", &["a", "b"]).await;
    send(&s, "bkt", "b").await;
    mark(&s, "a", 100).await;
    let copy = dir.join("copy.redb");
    let view = s.backup_snapshot(&copy).await.unwrap();
    assert_eq!((view.named_files, view.not_backed_up_count), (1, 1));
    let ix = Index::open(&copy).unwrap();
    assert_eq!(ix.waiting_files().unwrap(), WaitingFiles::default());
    assert_eq!(ix.unreadable_tried(1, 1_000).unwrap(), None);
}

/// The figures are of one instant: each write here queues one file and is one change, so
/// however it races a read, both counts know of it or neither does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_standing_is_of_one_instant() {
    let (_dir, s) = store("unread-standing", &["first"]).await;
    let s = Arc::new(s);
    let writer = tokio::spawn({
        let s = s.clone();
        async move {
            for i in 0..200 {
                put(&s, &format!("k{i}")).await;
            }
        }
    });
    let first = s.backup_standing().await.unwrap();
    let base = first.copy_seq - first.waiting.files;
    let mut seen = 0;
    while !writer.is_finished() {
        let now = s.backup_standing().await.unwrap();
        assert_eq!(now.copy_seq - now.waiting.files, base);
        seen += 1;
    }
    writer.await.unwrap();
    assert!(seen > 1);
    s.record_backup_copied(7).await.unwrap();
    let now = s.backup_standing().await.unwrap();
    assert_eq!(now.waiting, s.waiting_files().await.unwrap());
    assert_eq!(now.waiting.files, 201);
    assert_eq!(now.tier, s.tier_usage().await.unwrap());
    let seqs = s.backup_copy_seq().await.unwrap();
    assert_eq!((now.copy_seq, now.copied_seq), seqs);
    assert_eq!(seqs.1, Some(7));
}

/// What was stored is told from other bytes of the same size, by each kind of etag; one that
/// can't tell says so.
#[tokio::test]
async fn an_etag_tells_whose_bytes_a_segment_holds() {
    let (_dir, s) = store("unread-etag", &["one"]).await;
    let part = vec![1u8; 5 * 1024 * 1024];
    let up = s.create_multipart("bkt", "two", "x/y", None).await.unwrap();
    for (n, body) in [(1, &part[..]), (2, b"tail")] {
        s.upload_part("bkt", &up, n, body, None).await.unwrap();
    }
    s.complete_multipart("bkt", "two", &up, &[1, 2])
        .await
        .unwrap();
    let limit = ReadLimit::bytes_per_sec(1 << 40);
    for (key, n) in [("one", 1), ("two", 2)] {
        let j = job(&s, "bkt", key).await;
        let mut md5s = Vec::new();
        for seg in &j.segments {
            md5s.push(s.local_md5(seg, &limit).await.unwrap());
        }
        assert_eq!(md5s.len(), n);
        assert_eq!(j.meta.holds(&md5s), Some(true), "{key}");
        md5s[n - 1][0] ^= 1;
        assert_eq!(j.meta.holds(&md5s), Some(false), "{key}");
        md5s.push([0; 16]);
        assert_eq!(j.meta.holds(&md5s), None, "{key}");
    }
    let all = 2 * b"body".len() + part.len();
    assert_eq!(limit.taken(), all as u64, "counted as it is read");
    let mut longer = job(&s, "bkt", "one").await.segments.remove(0);
    longer.size += 1;
    assert!(s.local_md5(&longer, &limit).await.is_err());
}
