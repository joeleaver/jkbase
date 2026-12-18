//! Freeing a moved object's local segments only after its remote copies are checked, and
//! taking them back when a copy is lost (`index::release`). Also the crash case of a pending
//! row whose uploads never recorded a version.

use super::*;

/// A swap is offered for release with its remote segments, freed only by `release_swaps`,
/// and then no longer offered.
#[tokio::test]
async fn release_waits_for_the_backup_and_names_what_to_check() {
    let dir = root("tier-release");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "k", b"0123456789", StorageClass::StandardIa).await;
    let local_seg = row(&s, "bkt", "k").segments[0].id.clone();
    let before = s.index_seq().await.unwrap();
    move_object(&s, &remote, "bkt", "k").await;
    let after = s.index_seq().await.unwrap();

    assert!(s.release_candidates(before, 10).await.unwrap().is_empty());
    let c = s.release_candidates(after, 10).await.unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].seq, after);
    assert_eq!(c[0].remote, row(&s, "bkt", "k").segments);

    // A swap past the backup is never freed, whatever the caller passes.
    assert_eq!(s.release_swaps(&[after], before).await.unwrap(), 0);
    assert!(local(&dir).exists(&local_seg));
    assert_eq!(s.release_swaps(&[after], after).await.unwrap(), 1);
    assert!(!local(&dir).exists(&local_seg));
    assert!(s.release_candidates(after, 10).await.unwrap().is_empty());
    assert!(
        s.inner
            .index
            .dump_tables()
            .unwrap()
            .iter()
            .any(|(t, rows)| t == "moved" && rows.is_empty())
    );
    assert_totals_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A lost copy while the local segments wait: the object reads its local bytes again, is
/// queued to move afresh, its remote segment is garbage, and nothing will free the local
/// segment. Once released, a second loss can only be reported.
#[tokio::test]
async fn a_lost_copy_puts_the_object_back_on_its_local_segments() {
    let dir = root("tier-restore");
    let remote = Arc::new(MemRemote::default());
    let opts = OpenOptions {
        remote_reader: Some(remote.clone()),
        on_remote_retired: None,
    };
    let s = ObjectStore::open_with(&dir, opts).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "k", b"0123456789", StorageClass::StandardIa).await;
    let local_ref = row(&s, "bkt", "k").segments[0].clone();
    move_object(&s, &remote, "bkt", "k").await;
    let remote_id = row(&s, "bkt", "k").segments[0].id.clone();
    let seq = s.index_seq().await.unwrap();

    assert_eq!(
        s.restore_local(&remote_id).await.unwrap(),
        RestoreOutcome::Restored
    );
    assert_eq!(row(&s, "bkt", "k").segments, vec![local_ref.clone()]);
    remote.0.lock().unwrap().clear();
    let (_, body) = s.get_object("bkt", "k").await.unwrap();
    assert_eq!(read_all(body).await, b"0123456789");
    let queued = s.next_to_move(None, 10).await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].segments, vec![local_ref.clone()]);
    let garbage: Vec<String> = s.inner.index.remote_garbage_ids().unwrap();
    assert_eq!(garbage, vec![remote_id.clone()]);
    assert!(s.release_candidates(seq, 10).await.unwrap().is_empty());
    assert_eq!(
        s.release_local_after(seq).await.unwrap(),
        0,
        "live again, not awaiting"
    );
    assert!(local(&dir).exists(&local_ref.id));
    assert_eq!(
        s.restore_local(&remote_id).await.unwrap(),
        RestoreOutcome::NotLive
    );
    assert_totals_exact(&s);

    // Moved again and released: a loss now finds no local bytes to go back to.
    move_object(&s, &remote, "bkt", "k").await;
    let second = row(&s, "bkt", "k").segments[0].id.clone();
    let seq = s.index_seq().await.unwrap();
    assert_eq!(s.release_swaps(&[seq], seq).await.unwrap(), 1);
    assert_eq!(
        s.restore_local(&second).await.unwrap(),
        RestoreOutcome::LocalGone
    );
    assert_eq!(row(&s, "bkt", "k").segments[0].id, second);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An object overwritten after its move: the lost copy is garbage already, nothing is
/// restored, and the old local segment still waits for its backup as before.
#[tokio::test]
async fn a_lost_copy_of_an_overwritten_object_changes_nothing() {
    let dir = root("tier-restore-overwritten");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "k", b"old", StorageClass::StandardIa).await;
    move_object(&s, &remote, "bkt", "k").await;
    let remote_id = row(&s, "bkt", "k").segments[0].id.clone();
    put_class(&s, "bkt", "k", b"new", StorageClass::StandardIa).await;
    assert_eq!(
        s.restore_local(&remote_id).await.unwrap(),
        RestoreOutcome::NotLive
    );
    assert_eq!(s.inner.index.awaiting_backup().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The crash case: a pending row written before its uploads, whose versions were never
/// recorded, survives a restart and becomes garbage with no version, for the server to
/// delete by name (every version of it).
#[tokio::test]
async fn an_unrecorded_pending_row_survives_a_restart_as_versionless_garbage() {
    let dir = root("tier-crash-unwritten");
    let id = new_segment_id();
    let unwritten: Vec<RemoteCopy> = copies_for(&id)
        .into_iter()
        .map(|c| RemoteCopy {
            version_id: String::new(),
            ..c
        })
        .collect();
    {
        let s = ObjectStore::open(&dir).unwrap();
        let old = now_secs() - crate::index::PENDING_ORPHAN_AGE - 1;
        s.inner
            .index
            .add_remote_pending(&id, 7, &unwritten, old)
            .unwrap();
    }
    let s = ObjectStore::open(&dir).unwrap();
    let got = s.claim_remote_due(10).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].id, id);
    assert_eq!(got[0].copies, unwritten);
    for c in &unwritten {
        s.confirm_remote_deleted(&id, &c.target).await.unwrap();
    }
    assert!(s.claim_remote_due(10).await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
