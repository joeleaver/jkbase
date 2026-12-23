//! What the ledger reads of uploads nothing counts yet: a sweep of `segment_sent` one bounded
//! page at a time, and the files one let-go version left.

use super::backup::*;
use super::*;

/// A sweep in pages of one visits every sent file exactly once: the overwritten version's go
/// to the outbox, the live unnamed ones are handed back by file id, the named one is left.
#[tokio::test]
async fn settle_pages_through_every_sent_file() {
    let dir = root("bk-settle-pages");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    for k in ["a", "b", "c", "d"] {
        s.put_object("bkt", k, &b"payload"[..], "text/plain", None)
            .await
            .unwrap();
        upload(&s, &job(&s, "bkt", k).await).await;
    }
    assert_eq!(
        s.mark_sent(&job(&s, "bkt", "d").await).await.unwrap(),
        MarkOutcome::Named
    );
    let gone = job(&s, "bkt", "a").await;
    s.put_object("bkt", "a", &b"newer"[..], "text/plain", None)
        .await
        .unwrap();
    let (mut after, mut moved, mut unnamed, mut pages) = (None, 0, Vec::new(), 0);
    loop {
        let page = s.settle_uploads(after.as_deref(), 1).await.unwrap();
        pages += 1;
        moved += page.moved;
        unnamed.extend(page.unnamed);
        match page.next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    assert_eq!(pages, 5, "four rows, then the empty page that ends it");
    assert_eq!(moved, 1);
    assert_eq!(outbox(&s).await[0].1.segment, gone.segments[0].id);
    let mut ids: Vec<_> = unnamed
        .iter()
        .map(|(f, u)| (f.clone(), u.sealed_bytes))
        .collect();
    ids.sort();
    let mut want = Vec::new();
    for k in ["b", "c"] {
        let sent = sent_for(&job(&s, "bkt", k).await.segments[0]);
        want.push((sent.file_id, sent.sealed_size));
    }
    want.sort();
    assert_eq!(ids, want, "live, not named");
    assert_eq!(
        s.settle_uploads(None, 10).await.unwrap().moved,
        0,
        "settled"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A let-go version's files: the journalled upload at its journalled size, then the recorded
/// one, and nothing once it is named (the named counters hold it). Another version's rows
/// for the same segment ids are never its own.
#[tokio::test]
async fn job_uploads_lists_what_only_the_let_go_version_holds() {
    // Far past the journal's `since`: an upload in flight counts from the counting time.
    const NOW: u64 = 4_000_000_000;
    let dir = root("bk-job-uploads");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "k", &b"payload"[..], "text/plain", None)
        .await
        .unwrap();
    let j = job(&s, "bkt", "k").await;
    let seg = &j.segments[0];
    assert!(s.job_uploads(&j, NOW).await.unwrap().is_empty());
    let sent = sent_for(seg);
    s.begin_segment_send(&j, &seg.id, &sent.file_id, 4242)
        .await
        .unwrap();
    let pending = s.job_uploads(&j, NOW).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].0, sent.file_id);
    assert_eq!(
        (pending[0].1.sealed_bytes, pending[0].1.files),
        (4242, 1),
        "journalled size, the version's first segment"
    );
    assert_eq!(
        pending[0].1.sent_unix, NOW,
        "from the counting time, not its start"
    );
    let other = BackupJob {
        change: j.change + 1,
        ..j.clone()
    };
    assert!(s.job_uploads(&other, NOW).await.unwrap().is_empty());
    s.finish_segment_send(&seg.id, &sent, md5(&s, seg).await)
        .await
        .unwrap();
    let done = s.job_uploads(&j, NOW).await.unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].1.sealed_bytes, sent.sealed_size);
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Named);
    assert!(
        s.job_uploads(&j, NOW).await.unwrap().is_empty(),
        "named: counted"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
