//! Index snapshots for the off-host backup, and the sequence bump after a restore.

use super::backup::{job, send};
use super::*;

/// A store with rows in every table: buckets, objects, manifests, an open upload and its
/// part, a moved object (remote live, awaiting backup), a queued one (to move), local
/// pending and garbage, remote pending and garbage, the meta counters, and the backup
/// state: a named version, one queued with a send in flight, and an unnamed file.
pub(super) async fn populated(dir: &Path) -> (ObjectStore, MemRemote) {
    let remote = MemRemote::default();
    let s = ObjectStore::open(dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.create_bucket("other").await.unwrap();
    s.put_object("bkt", "plain", &b"hello"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(send(&s, "bkt", "plain").await, MarkOutcome::Named);
    s.put_object("bkt", "gone", &b"bye"[..], "text/plain", None)
        .await
        .unwrap();
    assert_eq!(send(&s, "bkt", "gone").await, MarkOutcome::Named);
    s.delete_object("bkt", "gone").await.unwrap();
    s.put_object("other", "sending", &b"in flight"[..], "text/plain", None)
        .await
        .unwrap();
    let j = job(&s, "other", "sending").await;
    s.begin_segment_send(&j, &j.segments[0].id, "f-sending", 99)
        .await
        .unwrap();
    put_class(&s, "bkt", "moved", b"0123456789", StorageClass::StandardIa).await;
    put_class(&s, "other", "queued", b"later", StorageClass::StandardIa).await;
    assert_eq!(
        move_object(&s, &remote, "bkt", "moved").await,
        SwapOutcome::Swapped
    );
    let up = s
        .create_multipart("bkt", "mp", "application/octet-stream", None)
        .await
        .unwrap();
    s.upload_part("bkt", &up, 1, &big(7)[..], None)
        .await
        .unwrap();
    let ix = &s.inner.index;
    let (pending, garbage) = (new_segment_id(), new_segment_id());
    ix.add_pending(&[pending, garbage.clone()], now_secs())
        .unwrap();
    ix.discard_pending(&[garbage], now_secs()).unwrap();
    let (rpending, rgarbage) = (new_segment_id(), new_segment_id());
    for id in [&rpending, &rgarbage] {
        ix.add_remote_pending(id, 1, &copies_for(id), now_secs())
            .unwrap();
    }
    assert!(ix.discard_remote_pending(&rgarbage, now_secs()).unwrap());
    // A part list an index copy sent, naming nothing live (it is only a row to copy).
    let list = crate::PartListRow {
        sent: super::backup::sent_for(&SegRef::local("list", 1)),
        entries: 1,
    };
    ix.record_part_list(&list, &[]).unwrap();
    (s, remote)
}

/// The copy holds every table's rows exactly, carries the live index's sequence number,
/// and opens as a store root serving the same objects.
#[tokio::test]
async fn snapshot_copies_every_table_and_reopens_as_a_store() {
    let dir = root("snap-copy");
    let (s, _remote) = populated(&dir).await;
    let dst_root = root("snap-copy-dst");
    std::fs::create_dir_all(&dst_root).unwrap();
    let dst = dst_root.join(".index.redb");

    let seq = s.snapshot_index(&dst).await.unwrap();
    assert_eq!(seq, s.index_seq().await.unwrap());
    assert!(seq > 0);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(dst.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(
        std::fs::read_dir(&dst_root).unwrap().count(),
        1,
        "no temp left"
    );

    let live = s.inner.index.dump_tables().unwrap();
    for table in [
        "buckets",
        "objects",
        "manifests",
        "uploads",
        "parts",
        "meta",
        "key_state",
        "backup_queue",
        "backup_sent",
        "segment_sent",
        "send_pending",
        "backup_unnamed",
    ] {
        let rows = &live.iter().find(|(n, _)| n == table).unwrap().1;
        assert!(!rows.is_empty(), "{table} populated");
    }
    let copy = ObjectStore::open(&dst_root).unwrap();
    assert_eq!(copy.inner.index.dump_tables().unwrap(), live);
    assert_eq!(copy.index_seq().await.unwrap(), seq);
    assert_eq!(
        copy.list_buckets().await.unwrap(),
        s.list_buckets().await.unwrap()
    );
    for (b, k) in [("bkt", "plain"), ("bkt", "moved"), ("other", "queued")] {
        assert_eq!(
            copy.head_object(b, k).await.unwrap(),
            s.head_object(b, k).await.unwrap()
        );
    }
    assert!(copy.head_object("bkt", "gone").await.is_err());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dst_root);
}

/// An existing destination is never replaced, even by a snapshot of the same index.
#[tokio::test]
async fn snapshot_refuses_an_existing_destination() {
    let dir = root("snap-exists");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let dst = dir.join("backup.redb");
    std::fs::write(&dst, b"keep me").unwrap();
    let err = s.snapshot_index(&dst).await.unwrap_err();
    assert!(matches!(&err, ObjectError::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists));
    assert_eq!(std::fs::read(&dst).unwrap(), b"keep me");
    let names = root_entries(&dir);
    assert!(
        !names.iter().any(|n| n.contains(".tmp-")),
        "temp removed: {names:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Writes, reads and swaps keep working while snapshots run, and each copy holds
/// exactly the swaps numbered at or below the number it returned: an object is remote in
/// the copy iff its swap committed first.
#[tokio::test]
async fn snapshots_run_beside_writes_and_swaps() {
    let dir = root("snap-concurrent");
    let (s, remote) = populated(&dir).await;
    let keys: Vec<String> = (0..12).map(|i| format!("m{i}")).collect();
    for k in &keys {
        put_class(&s, "bkt", k, k.as_bytes(), StorageClass::StandardIa).await;
    }
    let out = root("snap-concurrent-out");
    std::fs::create_dir_all(&out).unwrap();
    let mut seq_of = std::collections::HashMap::new();
    let mut snaps = Vec::new();
    for (i, k) in keys.iter().enumerate() {
        let (s2, dst) = (
            ObjectStore::open(&dir).unwrap(),
            out.join(format!("snap-{i}.redb")),
        );
        snaps.push(tokio::spawn(async move {
            s2.snapshot_index(&dst).await.unwrap()
        }));
        assert_eq!(
            move_object(&s, &remote, "bkt", k).await,
            SwapOutcome::Swapped
        );
        seq_of.insert(k.clone(), s.index_seq().await.unwrap());
        s.put_object("bkt", &format!("k{i}"), &b"x"[..], "text/plain", None)
            .await
            .unwrap();
        s.head_object("bkt", "plain").await.unwrap();
    }
    for (i, h) in snaps.into_iter().enumerate() {
        let seq = h.await.unwrap();
        let ix = Index::open(&out.join(format!("snap-{i}.redb"))).unwrap();
        assert_eq!(ix.index_seq().unwrap(), seq);
        for k in &keys {
            let remote_in_copy = ix.get_object("bkt", k).unwrap().segments[0]
                .remote
                .is_some();
            assert_eq!(remote_in_copy, seq_of[k] <= seq, "snapshot {i} key {k}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// After restoring an older snapshot, the bump keeps a release with the pre-restore
/// high sequence number from freeing a new swap's local segment.
#[tokio::test]
async fn bump_after_restore_keeps_new_swaps_local_copy() {
    let dir = root("snap-restore");
    let remote = MemRemote::default();
    let backup = root("snap-restore-backup");
    std::fs::create_dir_all(&backup).unwrap();
    let old = backup.join("old.redb");
    let old_high_seq = {
        let s = ObjectStore::open(&dir).unwrap();
        s.create_bucket("bkt").await.unwrap();
        put_class(&s, "bkt", "a", b"aaaa", StorageClass::StandardIa).await;
        move_object(&s, &remote, "bkt", "a").await;
        let (seq, _) = s.backup_copy_seq().await.unwrap();
        s.record_backup_copied(seq).await.unwrap();
        s.snapshot_index(&old).await.unwrap();
        put_class(&s, "bkt", "b", b"bbbb", StorageClass::StandardIa).await;
        move_object(&s, &remote, "bkt", "b").await;
        s.index_seq().await.unwrap()
    };
    std::fs::rename(&old, dir.join(INDEX_FILE)).unwrap();
    let s = ObjectStore::open(&dir).unwrap();
    assert!(
        s.index_seq().await.unwrap() < old_high_seq,
        "the restore rewound the sequence"
    );
    let (seq, copied) = s.backup_copy_seq().await.unwrap();
    assert_eq!(copied, Some(seq), "the last copy looks like one of this");
    s.bump_seq_past(old_high_seq).await.unwrap();
    assert_eq!(s.backup_copy_seq().await.unwrap(), (seq, None));
    assert_eq!(s.index_seq().await.unwrap(), old_high_seq + 1);
    s.bump_seq_past(0).await.unwrap();
    assert_eq!(
        s.index_seq().await.unwrap(),
        old_high_seq + 1,
        "never lowers"
    );

    put_class(&s, "bkt", "c", b"cccc", StorageClass::StandardIa).await;
    let seg = row(&s, "bkt", "c").segments[0].id.clone();
    assert_eq!(
        move_object(&s, &remote, "bkt", "c").await,
        SwapOutcome::Swapped
    );
    s.release_local_after(old_high_seq).await.unwrap();
    assert!(local(&dir).exists(&seg), "new swap's local copy kept");
    assert!(s.inner.index.awaiting_backup().unwrap().contains(&seg));
    s.release_local_after(s.index_seq().await.unwrap())
        .await
        .unwrap();
    assert!(!local(&dir).exists(&seg));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&backup);
}
