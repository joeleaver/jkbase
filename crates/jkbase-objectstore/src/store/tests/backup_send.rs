//! The sender's steps against the index: a crash between each (the store dropped and
//! reopened), and a customer's overwrite or delete racing them.

use super::backup::*;
use super::*;

/// Drop every handle and reopen, as a restart does: only what was committed survives.
fn restart(s: ObjectStore, dir: &Path) -> ObjectStore {
    drop(s);
    ObjectStore::open(dir).unwrap()
}

async fn one_object(tag: &str) -> (PathBuf, ObjectStore) {
    let dir = root(tag);
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "k", &b"payload"[..], "text/plain", None)
        .await
        .unwrap();
    (dir, s)
}

/// A crash after the journal row, before any byte: the restart sees the pending send;
/// abandoning it (the file isn't at the provider) leaves the version queued afresh.
#[tokio::test]
async fn a_crash_after_begin_leaves_a_send_to_resolve() {
    let (dir, s) = one_object("bk-crash-begin").await;
    let j = job(&s, "bkt", "k").await;
    let seg = &j.segments[0];
    s.begin_segment_send(&j, &seg.id, "f1").await.unwrap();
    s.begin_segment_send(&j, &seg.id, "f1").await.unwrap(); // a repeat is a no-op
    assert!(s.begin_segment_send(&j, &seg.id, "f2").await.is_err());
    let s = restart(s, &dir);
    let p = s.pending_sends().await.unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(
        (p[0].segment.as_str(), p[0].file_id.as_str(), p[0].change),
        (seg.id.as_str(), "f1", j.change)
    );
    assert_eq!((p[0].bucket.as_str(), p[0].key.as_str()), ("bkt", "k"));
    assert!(s.abandon_segment_send(&seg.id).await.unwrap());
    assert!(!s.abandon_segment_send(&seg.id).await.unwrap());
    assert!(s.pending_sends().await.unwrap().is_empty());
    assert_eq!(job(&s, "bkt", "k").await, j);
    assert_eq!(send(&s, "bkt", "k").await, MarkOutcome::Named);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A crash with the upload done but not recorded: the restart resolves it as arrived and
/// finishes it. A finish for a file that isn't the pending one is refused.
#[tokio::test]
async fn a_crash_mid_upload_is_finished_from_the_journal() {
    let (dir, s) = one_object("bk-crash-upload").await;
    let j = job(&s, "bkt", "k").await;
    let sent = sent_for(&j.segments[0]);
    s.begin_segment_send(&j, &j.segments[0].id, &sent.file_id)
        .await
        .unwrap();
    let s = restart(s, &dir);
    let wrong = SentSegment {
        file_id: "someone-else".into(),
        ..sent.clone()
    };
    assert!(
        s.finish_segment_send(&j.segments[0].id, &wrong)
            .await
            .is_err()
    );
    assert_eq!(s.pending_sends().await.unwrap().len(), 1, "refusal kept it");
    s.finish_segment_send(&j.segments[0].id, &sent)
        .await
        .unwrap();
    assert!(s.pending_sends().await.unwrap().is_empty());
    assert!(
        s.finish_segment_send(&j.segments[0].id, &sent)
            .await
            .is_err()
    );
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Named);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A crash after the file is recorded, before naming: the queue hands the version out
/// again with that segment uploaded, and the sender only names it. A crash after naming
/// leaves nothing queued, and a repeated mark changes nothing.
#[tokio::test]
async fn a_crash_after_finish_or_mark_resumes_where_it_stopped() {
    let (dir, s) = one_object("bk-crash-finish").await;
    let j = job(&s, "bkt", "k").await;
    upload(&s, &j).await;
    let s = restart(s, &dir);
    assert_eq!(
        s.settle_uploads().await.unwrap(),
        0,
        "live: kept for the resume"
    );
    let again = job(&s, "bkt", "k").await;
    assert_eq!(again.uploaded, vec![j.segments[0].id.clone()]);
    assert_eq!(s.mark_sent(&again).await.unwrap(), MarkOutcome::Named);
    let s = restart(s, &dir);
    assert!(queued(&s).await.is_empty());
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::AlreadyNamed);
    assert!(outbox(&s).await.is_empty());
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sender that died with files sent for a version a customer then replaced: the restart's
/// settle moves them to the outbox. Naming is refused for a version not fully sent.
#[tokio::test]
async fn settle_moves_a_dead_senders_orphans_to_the_outbox() {
    let (dir, s) = one_object("bk-settle").await;
    let j = job(&s, "bkt", "k").await;
    upload(&s, &j).await;
    let s = restart(s, &dir);
    s.put_object("bkt", "k", &b"newer"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(s.settle_uploads().await.unwrap(), 1);
    assert_eq!(outbox(&s).await[0].0, j.segments[0].id);
    assert_eq!(s.settle_uploads().await.unwrap(), 0);
    let newer = job(&s, "bkt", "k").await;
    assert!(newer.uploaded.is_empty());
    assert!(
        s.mark_sent(&newer).await.is_err(),
        "nothing of it is off-host"
    );
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A customer's overwrite during a send: the version that finished is still named (the
/// newest off-host), the overwrite stays queued, and naming it later unnames the first.
/// A job the sender gives up on keeps its uploads only while it is live.
#[tokio::test]
async fn an_overwrite_during_a_send_names_the_older_version() {
    let (dir, s) = one_object("bk-overwrite").await;
    let j = job(&s, "bkt", "k").await;
    upload(&s, &j).await;
    s.put_object("bkt", "k", &b"newer"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Named);
    assert_eq!(sent_change(&s, "bkt", "k"), Some(j.change));
    let newer = job(&s, "bkt", "k").await;
    assert!(newer.change > j.change);
    assert_backup_exact(&s);

    // Half sent, given up while live: kept. Then overwritten and given up: released.
    let seg = &newer.segments[0];
    s.begin_segment_send(&newer, &seg.id, "fn").await.unwrap();
    s.finish_segment_send(
        &seg.id,
        &SentSegment {
            file_id: "fn".into(),
            ..sent_for(seg)
        },
    )
    .await
    .unwrap();
    assert_eq!(s.release_job(&newer).await.unwrap(), 0);
    s.put_object("bkt", "k", &b"newest"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(s.release_job(&newer).await.unwrap(), 1);
    assert_eq!(outbox(&s).await.len(), 1);
    assert_eq!(
        sent_change(&s, "bkt", "k"),
        Some(j.change),
        "first still named"
    );
    assert_backup_exact(&s);

    assert_eq!(send(&s, "bkt", "k").await, MarkOutcome::Named);
    let ids: Vec<_> = outbox(&s).await.into_iter().map(|(id, _)| id).collect();
    assert!(ids.contains(&j.segments[0].id), "first unnamed: {ids:?}");
    assert!(queued(&s).await.is_empty());
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A delete during a send: naming is refused and the files go to the outbox. A delete of a
/// named key unnames it.
#[tokio::test]
async fn a_delete_during_a_send_sends_its_files_to_the_outbox() {
    let (dir, s) = one_object("bk-delete-during").await;
    let j = job(&s, "bkt", "k").await;
    upload(&s, &j).await;
    s.delete_object("bkt", "k").await.unwrap();
    assert!(queued(&s).await.is_empty());
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Stale);
    assert_eq!(sent_change(&s, "bkt", "k"), None);
    assert_eq!(outbox(&s).await.len(), 1);
    assert_eq!(s.backup_named().await.unwrap(), (0, 0));
    assert_backup_exact(&s);

    s.put_object("bkt", "named", &b"x"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(send(&s, "bkt", "named").await, MarkOutcome::Named);
    s.delete_object("bkt", "named").await.unwrap();
    assert_eq!(sent_change(&s, "bkt", "named"), None);
    assert_eq!(outbox(&s).await.len(), 2);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A delete before the send: once the segment is reclaimed, a local read is `NotFound`.
#[tokio::test]
async fn a_delete_before_a_send_fails_the_local_read() {
    let (dir, s) = one_object("bk-delete-before").await;
    let j = job(&s, "bkt", "k").await;
    s.delete_object("bkt", "k").await.unwrap();
    s.collect_garbage().await.unwrap();
    match s.local_source(&j.segments[0]).await {
        Err(ObjectError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("read a reclaimed segment"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A key deleted and recreated is born anew: a send of the old incarnation, however it
/// interleaves, is never named for the new one.
#[tokio::test]
async fn a_recreated_key_never_gets_its_old_version_back() {
    let (dir, s) = one_object("bk-recreate").await;
    let old = job(&s, "bkt", "k").await;
    upload(&s, &old).await;
    s.delete_object("bkt", "k").await.unwrap();
    s.put_object("bkt", "k", &b"reborn"[..], "text/plain", None)
        .await
        .unwrap();
    let new = job(&s, "bkt", "k").await;
    assert!(new.change > old.change);
    assert_eq!(s.mark_sent(&old).await.unwrap(), MarkOutcome::Stale);
    assert_eq!(sent_change(&s, "bkt", "k"), None);
    assert_eq!(job(&s, "bkt", "k").await, new, "the new one still queued");

    // Named, then deleted and recreated: the old named row went with the delete.
    assert_eq!(send(&s, "bkt", "k").await, MarkOutcome::Named);
    s.delete_object("bkt", "k").await.unwrap();
    s.put_object("bkt", "k", &b"third"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(sent_change(&s, "bkt", "k"), None);
    assert!(
        s.mark_sent(&new).await.is_err(),
        "its files are in the outbox"
    );
    assert_eq!(sent_change(&s, "bkt", "k"), None);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A version sent after a newer one was named is refused: naming only ever moves forward.
#[tokio::test]
async fn an_older_send_never_replaces_a_newer_named_one() {
    let (dir, s) = one_object("bk-order").await;
    let old = job(&s, "bkt", "k").await;
    upload(&s, &old).await;
    s.put_object("bkt", "k", &b"newer"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(send(&s, "bkt", "k").await, MarkOutcome::Named);
    let named = sent_change(&s, "bkt", "k");
    assert_eq!(s.mark_sent(&old).await.unwrap(), MarkOutcome::Stale);
    assert_eq!(sent_change(&s, "bkt", "k"), named);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}
