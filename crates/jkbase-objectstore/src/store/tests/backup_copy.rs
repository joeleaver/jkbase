//! What index copies keep in the engine: part lists, their members, and the copy seq that
//! tells an unchanged root apart.

use super::backup::*;
use super::*;
use crate::PartListRow;

fn list_row(id: &str, entries: u64) -> PartListRow {
    PartListRow {
        sent: SentSegment {
            file_id: id.into(),
            version_id: format!("v-{id}"),
            sealed_size: 100,
            sealed_sha256: "22".repeat(32),
            inner_size: 60,
            encoding: "zstd".into(),
            data_size: 500,
            data_sha256: "33".repeat(32),
            list: None,
        },
        entries,
    }
}

/// `(segment, file id, list)` of every part a fresh copy names.
async fn parts(s: &ObjectStore, tag: &str) -> Vec<(String, String, Option<String>)> {
    let d = root(tag);
    std::fs::create_dir_all(&d).unwrap();
    let dst = d.join("copy.redb");
    s.backup_snapshot(&dst).await.unwrap();
    let out = crate::BackupCopyReader::open(&dst)
        .unwrap()
        .parts(None, usize::MAX)
        .unwrap()
        .into_iter()
        .map(|p| (p.segment, p.sent.file_id, p.sent.list))
        .collect();
    let _ = std::fs::remove_dir_all(&d);
    out
}

/// A list points exactly its members still holding the file it lists at it; a repeat id is
/// refused; forgetting it leaves the members pointing at no row.
#[tokio::test]
async fn a_part_list_points_only_its_current_members_at_it() {
    let dir = root("copy-lists");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let mut seg = std::collections::BTreeMap::new();
    for k in ["a", "b", "c"] {
        s.put_object("bkt", k, k.as_bytes(), "text/plain", None)
            .await
            .unwrap();
        seg.insert(k, job(&s, "bkt", k).await.segments[0].id.clone());
        assert_eq!(send(&s, "bkt", k).await, MarkOutcome::Named);
    }
    let file = |k: &str| format!("f-{}", seg[k]);
    assert_eq!(parts(&s, "copy-lists-1").await.len(), 3);
    // `c` is deleted after the copy was taken; `b`'s member names a file it doesn't hold.
    s.delete_object("bkt", "c").await.unwrap();
    let members = vec![
        (seg["a"].clone(), file("a")),
        (seg["b"].clone(), "f-someone-else".into()),
        (seg["c"].clone(), file("c")),
    ];
    let row = list_row("L1", 3);
    assert_eq!(s.record_part_list(&row, members.clone()).await.unwrap(), 1);
    assert!(
        s.record_part_list(&row, members).await.is_err(),
        "immutable"
    );
    assert_eq!(s.part_lists().await.unwrap(), [("L1".to_string(), row)]);

    let mut after = parts(&s, "copy-lists-2").await;
    after.sort_by_key(|p| p.1.clone());
    let mut want = vec![
        (seg["a"].clone(), file("a"), Some("L1".to_string())),
        (seg["b"].clone(), file("b"), None),
    ];
    want.sort_by_key(|p| p.1.clone());
    assert_eq!(after, want, "c's part went with it; b keeps out");

    s.forget_part_lists(&["L1".into(), "never".into()])
        .await
        .unwrap();
    assert!(s.part_lists().await.unwrap().is_empty());
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The copy seq moves with every change to what a copy holds (a write, a naming, a delete)
/// and with nothing else (recording a list); the copied mark only rises; a copy keeps the
/// seq but neither the mark nor any list row.
#[tokio::test]
async fn the_copy_seq_moves_with_what_a_copy_holds() {
    let dir = root("copy-seq");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let seq = || async { s.backup_copy_seq().await.unwrap() };
    let (s0, copied) = seq().await;
    assert_eq!(copied, None);
    s.put_object("bkt", "k", &b"one"[..], "text/plain", None)
        .await
        .unwrap();
    let (s1, _) = seq().await;
    assert!(s1 > s0, "a write");
    send(&s, "bkt", "k").await;
    let (s2, _) = seq().await;
    assert!(s2 > s1, "a naming, with no live-row change");
    let p = parts(&s, "copy-seq-1").await;
    s.record_part_list(&list_row("L", 1), vec![(p[0].0.clone(), p[0].1.clone())])
        .await
        .unwrap();
    assert_eq!(seq().await.0, s2, "a list changes nothing a copy holds");

    s.record_backup_copied(s2).await.unwrap();
    s.record_backup_copied(s1).await.unwrap();
    assert_eq!(seq().await, (s2, Some(s2)), "only ever raised");

    let out = root("copy-seq-out");
    std::fs::create_dir_all(&out).unwrap();
    let view = s.backup_snapshot(&out.join(".index.redb")).await.unwrap();
    assert_eq!(view.copy_seq, s2);
    let copy = ObjectStore::open(&out).unwrap();
    assert_eq!(copy.backup_copy_seq().await.unwrap(), (s2, None));
    assert!(copy.part_lists().await.unwrap().is_empty());

    s.delete_object("bkt", "k").await.unwrap();
    let s3 = seq().await;
    assert!(s3.0 > s2, "a delete");
    for gone in ["k", "never"] {
        s.delete_object("bkt", gone).await.unwrap();
    }
    assert_eq!(seq().await, s3, "a delete of what isn't there");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// A copy holds the bucket rows, so creating or deleting a bucket, or changing its CORS,
/// moves the copy seq; a refused delete doesn't.
#[tokio::test]
async fn bucket_changes_move_the_copy_seq() {
    let dir = root("copy-seq-buckets");
    let s = ObjectStore::open(&dir).unwrap();
    let seq = || async { s.backup_copy_seq().await.unwrap().0 };
    let s0 = seq().await;
    s.create_bucket("bkt").await.unwrap();
    let s1 = seq().await;
    assert!(s1 > s0, "a create");
    let cors = crate::CorsConfig { rules: Vec::new() };
    s.put_bucket_cors("bkt", &cors).await.unwrap();
    let s2 = seq().await;
    assert!(s2 > s1, "a CORS change");
    s.put_object("bkt", "k", &b"x"[..], "text/plain", None)
        .await
        .unwrap();
    let s3 = seq().await;
    assert!(s.delete_bucket("bkt").await.is_err());
    assert_eq!(seq().await, s3, "a refused delete changes nothing");
    s.delete_object("bkt", "k").await.unwrap();
    let s4 = seq().await;
    s.delete_bucket("bkt").await.unwrap();
    assert!(seq().await > s4, "a delete");
    let _ = std::fs::remove_dir_all(&dir);
}
