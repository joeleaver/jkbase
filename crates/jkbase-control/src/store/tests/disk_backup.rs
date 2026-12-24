use super::*;
use jkbase_backup::{ItemId, ItemKind};

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

fn row(s: &Store, id: &str) -> Project {
    s.get_project(id).unwrap().unwrap()
}

fn set(s: &Store, id: &str, on: bool) -> DiskBackupChange {
    let generation = row(s, id).generation.unwrap();
    s.set_disk_backup(id, &generation, on).unwrap()
}

fn begin(s: &Store, id: &str) -> Option<ItemId> {
    s.disk_backup_item(id, &row(s, id).generation.unwrap())
        .unwrap()
}

fn copy(s: &Store, item: &ItemId, name: &str, bytes: u64) -> Result<()> {
    let record = SentObject {
        name: name.into(),
        version_id: "v".into(),
    };
    let main = CopyFile {
        file_id: name.into(),
        version_id: "v".into(),
        sealed_size: 1,
        sealed_sha256: String::new(),
        inner_size: 1,
        encoding: "none".into(),
        data_size: 1 << 33,
        data_sha256: String::new(),
    };
    s.record_disk_copy(item, record, 1, main, bytes)
}

/// Move the times of `item` and of its copies, as if it had all happened then.
fn at(s: &Store, item: &ItemId, retired: Option<u64>, sent: &[(&str, u64)]) {
    let txn = s.db.begin_write().unwrap();
    {
        let mut items = txn.open_table(BACKUP_ITEMS).unwrap();
        let mut i: BackupItem =
            serde_json::from_slice(items.get(item.to_hex().as_str()).unwrap().unwrap().value())
                .unwrap();
        i.retired_unix = retired;
        let v = serde_json::to_vec(&i).unwrap();
        items.insert(item.to_hex().as_str(), v.as_slice()).unwrap();
        let mut copies = txn.open_table(BACKUP_COPIES).unwrap();
        for (name, t) in sent {
            let key = format!("{item}:{:020}:{name}", 1);
            let mut c: BackupCopy =
                serde_json::from_slice(copies.get(key.as_str()).unwrap().unwrap().value()).unwrap();
            c.sent_unix = *t;
            let v = serde_json::to_vec(&c).unwrap();
            copies.insert(key.as_str(), v.as_slice()).unwrap();
        }
    }
    txn.commit().unwrap();
}

#[test]
fn off_by_default_and_each_change_is_told_once() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    assert_eq!(s.disk_backup_since(&row(&s, "alpha")).unwrap(), None);
    assert_eq!(begin(&s, "alpha"), None, "no copy while off");
    assert_eq!(set(&s, "alpha", false), DiskBackupChange::None);
    assert_eq!(set(&s, "alpha", true), DiskBackupChange::TurnedOn);
    let item = begin(&s, "alpha").unwrap();
    assert_eq!(set(&s, "alpha", true), DiskBackupChange::None);
    assert_eq!(begin(&s, "alpha"), Some(item));
    assert!(s.disk_backup_since(&row(&s, "alpha")).unwrap().is_some());
}

/// Off retires the item, so its copies go; on again is a new one, never the retired one revived.
/// Turned off before any copy, there is nothing to say goodbye to.
#[test]
fn off_retires_the_item_and_on_again_makes_another() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    set(&s, "alpha", true);
    assert_eq!(set(&s, "alpha", false), DiskBackupChange::TurnedOff);
    assert!(s.pending_retire_notes().unwrap().is_empty());
    assert!(s.list_backup_items("alpha").unwrap().is_empty());

    set(&s, "alpha", true);
    let first = begin(&s, "alpha").unwrap();
    let g = row(&s, "alpha").generation.unwrap();
    let files = s.backup_item("alpha", &g, ItemKind::Files, "f").unwrap();
    set(&s, "alpha", false);
    assert_eq!(s.pending_retire_notes().unwrap(), [first]);
    assert_eq!(begin(&s, "alpha"), None);
    set(&s, "alpha", true);
    let second = begin(&s, "alpha").unwrap();
    assert_ne!(second, first);
    let what = |i| s.get_backup_item(i).unwrap().unwrap().what;
    assert_ne!(what(&first), what(&second));
    let files = s.get_backup_item(&files).unwrap().unwrap();
    assert_eq!(files.retired_unix, None, "nothing else is turned off");
}

/// A delete turns it off, and whoever registers the slug next starts off. A change meant for the
/// project that was there doesn't reach the new one.
#[test]
fn a_reregistered_project_starts_off_and_takes_no_old_change() {
    for tombstone in [false, true] {
        let (s, _d) = store();
        project(&s, "alpha", "a");
        let old = row(&s, "alpha").generation.unwrap();
        set(&s, "alpha", true);
        let item = begin(&s, "alpha").unwrap();
        if tombstone {
            s.tombstone_project("alpha").unwrap().unwrap();
            s.clear_project_tombstone("alpha").unwrap();
        } else {
            s.delete_project("alpha").unwrap();
        }
        assert_eq!(s.pending_retire_notes().unwrap(), [item]);
        for on in [true, false] {
            assert!(s.set_disk_backup("alpha", &old, on).is_err(), "gone");
        }
        project(&s, "alpha", "b");
        assert_eq!(s.disk_backup_since(&row(&s, "alpha")).unwrap(), None);
        for on in [true, false] {
            assert!(s.set_disk_backup("alpha", &old, on).is_err(), "another's");
        }
        assert!(s.disk_backup_item("alpha", &old).is_err());
        assert_eq!(begin(&s, "alpha"), None);
    }
}

/// Only the setting makes a disk's item: any other way in would start a paid backup.
#[test]
fn nothing_else_turns_it_on() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = row(&s, "alpha").generation.unwrap();
    assert!(s.backup_item("alpha", &g, ItemKind::Disk, "d").is_err());
    assert!(
        s.note_backup_item("alpha", &g, ItemKind::Disk, "d")
            .is_err()
    );
    // The project's row isn't where it is kept, so no write of a stale row changes it.
    set(&s, "alpha", true);
    s.update_project(&row(&s, "alpha")).unwrap();
    assert!(s.disk_backup_since(&row(&s, "alpha")).unwrap().is_some());
}

/// A server from before disk backups reads the rows, and its control-store copies know every table.
#[test]
fn an_older_server_reads_what_is_kept() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    set(&s, "alpha", true);
    let item = begin(&s, "alpha").unwrap();
    let kept = serde_json::to_value(s.get_backup_item(&item).unwrap().unwrap()).unwrap();
    let mut keys: Vec<_> = kept.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    let known = [
        "created_unix",
        "kind",
        "project_generation",
        "project_id",
        "retire_note",
        "retired_unix",
        "tenant_id",
        "what",
    ];
    assert_eq!(keys, known);
}

/// Each copy's figure holds until the next, the last until it is turned off or now; one without a
/// figure changes nothing. On again adds, never twice for the same time.
#[test]
fn billed_from_each_copy_to_the_next_and_not_once_off() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let billed = |now| {
        let spans = s.disk_billed(&row(&s, "alpha"), now).unwrap();
        let mut v: Vec<_> = spans.iter().map(|s| (s.bytes, s.from, s.until)).collect();
        v.sort_by_key(|s| s.1);
        v
    };
    set(&s, "alpha", true);
    assert!(billed(1_000).is_empty(), "nothing before the first copy");
    let a = begin(&s, "alpha").unwrap();
    copy(&s, &a, "a1", 10).unwrap();
    copy(&s, &a, "a2", 20).unwrap();
    set(&s, "alpha", false);
    set(&s, "alpha", true);
    let b = begin(&s, "alpha").unwrap();
    copy(&s, &b, "b1", 5).unwrap();
    at(&s, &a, Some(300), &[("a1", 100), ("a2", 200)]);
    at(&s, &b, None, &[("b1", 400)]);
    let want = [(10, 100, 200), (20, 200, 300), (5, 400, 1_000)];
    assert_eq!(billed(1_000), want);
    assert_eq!(billed(150), [(10, 100, 150)], "nothing still to come");
}

#[test]
fn a_disk_copy_says_what_it_is_billed_on_and_no_other_does() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    set(&s, "alpha", true);
    let disk = begin(&s, "alpha").unwrap();
    let r = SentObject {
        name: "r".into(),
        version_id: "v".into(),
    };
    assert!(s.record_backup_copy(&disk, r, 1).is_err());
    let g = row(&s, "alpha").generation.unwrap();
    let mail = s.backup_item("alpha", &g, ItemKind::Mail, "m").unwrap();
    assert!(copy(&s, &mail, "m1", 5).is_err());
    copy(&s, &disk, "d1", 5).unwrap();
}
