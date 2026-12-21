//! Two edges of the backup state the sender meets: an empty object of any class is sent
//! (nothing else holds its key off-host until the mover takes it), and a copy is still made,
//! never falsely refused, on a store whose remote tables hold real rows.

use super::backup::*;
use super::backup_view::copy_root;
use super::*;

fn keys_of(jobs: &[BackupJob]) -> Vec<String> {
    jobs.iter()
        .map(|j| format!("{}/{}", j.bucket, j.key))
        .collect()
}

fn table<'a>(d: &'a [(String, Vec<String>)], t: &str) -> &'a [String] {
    &d.iter().find(|(n, _)| n == t).unwrap().1
}

/// An empty slow-class object is queued and named like a standard one (a slow one with
/// bytes still isn't); a copy names it. The mover still takes it (one empty segment of size
/// 0 swaps like any other), which unnames the send; `restore_local` brings back its local id,
/// which queues and sends afresh. The layout-4 migration queues it too.
#[tokio::test]
async fn an_empty_object_of_any_class_is_sent() {
    let dir = root("bk-empty-slow");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "empty", b"", StorageClass::StandardIa).await;
    put_class(&s, "bkt", "full", b"bytes", StorageClass::StandardIa).await;
    assert_eq!(keys_of(&queued(&s).await), ["bkt/empty"]);
    assert_eq!(send(&s, "bkt", "empty").await, MarkOutcome::Named);
    assert!(queued(&s).await.is_empty());
    assert_eq!(s.backup_named().await.unwrap(), (40, 1));
    assert_backup_exact(&s);

    let (out, dst) = copy_root("bk-empty-slow-out");
    let view = s.backup_snapshot(&dst).await.unwrap();
    assert_eq!((view.named_bytes, view.named_files), (40, 1));
    let missing: Vec<_> = view.not_backed_up.iter().map(|n| n.key.as_str()).collect();
    assert_eq!(missing, ["full"], "the empty one is in the copy");
    let copy = ObjectStore::open(&out).unwrap();
    let meta = copy.head_object("bkt", "empty").await.unwrap();
    assert_eq!(
        (meta.size, meta.storage_class),
        (0, StorageClass::StandardIa)
    );
    drop(copy);

    assert_eq!(
        move_object(&s, &remote, "bkt", "empty").await,
        SwapOutcome::Swapped
    );
    assert_eq!(sent_change(&s, "bkt", "empty"), None, "the swap unnamed it");
    let out_rows = outbox(&s).await;
    assert_eq!(out_rows.len(), 1);
    assert!(queued(&s).await.is_empty(), "remote: nothing to send");
    assert_backup_exact(&s);

    // The ledger has the outbox row (keyed by its file id) before the id comes back.
    let ids: Vec<String> = out_rows.into_iter().map(|(id, _)| id).collect();
    s.forget_unnamed(&ids).await.unwrap();
    let remote_id = row(&s, "bkt", "empty").segments[0].id.clone();
    assert_eq!(
        s.restore_local(&remote_id).await.unwrap(),
        RestoreOutcome::Restored
    );
    assert_eq!(keys_of(&queued(&s).await), ["bkt/empty"]);
    assert_eq!(send(&s, "bkt", "empty").await, MarkOutcome::Named);
    assert_backup_exact(&s);
    drop(s);

    let s = ObjectStore::open(&dir).unwrap();
    s.inner.index.forget_backup_state().unwrap();
    s.inner.index.set_layout(crate::index::LAYOUT_V3).unwrap();
    drop(s);
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(keys_of(&queued(&s).await), ["bkt/empty"]);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// Real remote rows, as the slow tier leaves them, don't refuse a copy: an overwritten
/// remote object (its copies garbage), a move in flight (pending, not yet swapped), and a
/// `restore_local` (the remote copies it gave up, garbage). Each row is kept in the copy so a
/// restore still deletes it, and the copy names what is off-host around them.
#[tokio::test]
async fn real_remote_garbage_and_pending_rows_still_copy() {
    let dir = root("view-real-remote-rows");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "plain", &b"standard"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(send(&s, "bkt", "plain").await, MarkOutcome::Named);
    for k in ["overwritten", "back", "kept"] {
        put_class(&s, "bkt", k, k.as_bytes(), StorageClass::StandardIa).await;
        assert_eq!(
            move_object(&s, &remote, "bkt", k).await,
            SwapOutcome::Swapped
        );
    }
    // An overwrite retires the remote version's copies to garbage.
    s.put_object(
        "bkt",
        "overwritten",
        &b"now standard"[..],
        "text/plain",
        None,
    )
    .await
    .unwrap();
    assert_eq!(send(&s, "bkt", "overwritten").await, MarkOutcome::Named);
    // A move in flight: its pending row is written before the first byte leaves.
    put_class(&s, "bkt", "moving", b"on its way", StorageClass::StandardIa).await;
    let inflight = new_segment_id();
    s.add_remote_pending(&inflight, 10, &copies_for(&inflight))
        .await
        .unwrap();
    // A restore gives the remote copies up.
    let back_id = row(&s, "bkt", "back").segments[0].id.clone();
    assert_eq!(
        s.restore_local(&back_id).await.unwrap(),
        RestoreOutcome::Restored
    );
    let live = s.inner.index.dump_tables().unwrap();
    let garbage = table(&live, "remote_garbage");
    assert_eq!(
        garbage.len(),
        2,
        "the overwritten and the restored copies: {garbage:?}"
    );
    assert_eq!(
        table(&live, "remote_pending").len(),
        1,
        "the move in flight"
    );

    let (out, dst) = copy_root("view-real-remote-rows-out");
    let view = s.backup_snapshot(&dst).await.unwrap();
    assert_eq!(
        (view.named_bytes, view.named_files),
        s.backup_named().await.unwrap()
    );
    assert_eq!(view.named_files, 2, "plain, overwritten");
    let mut missing: Vec<_> = view.not_backed_up.iter().map(|n| n.key.as_str()).collect();
    missing.sort();
    assert_eq!(missing, ["back", "moving"], "slow bytes still local");
    let copy = ObjectStore::open(&out).unwrap();
    let copied = copy.inner.index.dump_tables().unwrap();
    for t in ["remote_garbage", "remote_pending"] {
        assert_eq!(table(&copied, t), table(&live, t), "{t} kept");
    }
    let mut names: Vec<_> = copy
        .list_objects("bkt", "", None, 100)
        .await
        .unwrap()
        .objects
        .into_iter()
        .map(|m| m.key)
        .collect();
    names.sort();
    assert_eq!(names, ["kept", "overwritten", "plain"]);
    assert_eq!(
        row(&copy, "bkt", "kept").segments,
        row(&s, "bkt", "kept").segments
    );
    assert_backup_exact(&copy);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}
