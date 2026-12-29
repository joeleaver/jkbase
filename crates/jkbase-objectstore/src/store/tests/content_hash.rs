//! The SHA-256 of objects stored without one.

use super::backup::assert_backup_exact;
use super::backup_view::{copy_root, mixed};
use super::*;
use crate::check_backup_copy;
use redb::{Database, ReadableTable, TableDefinition};
use sha2::Sha256;

const OBJECTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("objects");

/// A row from before the field reads as before, and is hashed when asked for.
#[tokio::test]
async fn an_older_row_is_read_and_hashed_when_asked() {
    let dir = root("hash-older");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let whole = [big(1), b"tail".to_vec()].concat();
    let written = s
        .put_object("bkt", "k", &whole[..], "text/plain", None)
        .await
        .unwrap();
    drop(s);
    let db = Database::open(ObjectStore::index_path(&dir)).unwrap();
    let w = db.begin_write().unwrap();
    {
        let mut t = w.open_table(OBJECTS).unwrap();
        let row = t.get(&b"bkt\0k"[..]).unwrap().unwrap().value().to_vec();
        let mut row: serde_json::Value = serde_json::from_slice(&row).unwrap();
        assert!(row.as_object_mut().unwrap().remove("sha256").is_some());
        let row = serde_json::to_vec(&row).unwrap();
        t.insert(&b"bkt\0k"[..], row.as_slice()).unwrap();
    }
    w.commit().unwrap();
    drop(db);

    let s = ObjectStore::open(&dir).unwrap();
    let (meta, body) = s.get_object("bkt", "k").await.unwrap();
    assert_eq!(meta.sha256, None);
    assert!(meta.same_version(&written));
    assert_eq!(read_all(body).await, whole);
    let hash = s.object_sha256("bkt", "k").await.unwrap();
    assert_eq!(hash, hex(&Sha256::digest(&whole)));
    assert_eq!(s.head_object("bkt", "k").await.unwrap(), written);
    assert!(matches!(
        s.object_sha256("bkt", "none").await,
        Err(ObjectError::NoSuchKey(_))
    ));
}

/// Hashed after it was sent, an object isn't another version for it: nothing is sent again, and the
/// copy, whose sent row says no hash, is whole and restores.
#[tokio::test]
async fn hashing_what_was_sent_changes_nothing_for_the_backup() {
    let (s, _remote, _) = mixed(&root("hash-sent")).await;
    assert_eq!(s.head_object("bkt", "mp").await.unwrap().sha256, None);
    s.object_sha256("bkt", "mp").await.unwrap();
    assert_backup_exact(&s);
    let (_out, dst) = copy_root("hash-sent-out");
    let view = s.backup_snapshot(&dst).await.unwrap();
    assert!(view.not_backed_up.iter().all(|n| n.key != "mp"));
    assert_eq!(check_backup_copy(&dst, view.seq).unwrap().objects, 6);
}
