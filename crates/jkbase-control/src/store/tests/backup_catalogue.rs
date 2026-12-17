use super::*;
use jkbase_backup::{ItemId, ItemKind};

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

fn generation(store: &Store, id: &str) -> String {
    store.project_generation(id).unwrap().unwrap()
}

fn sent(name: &str) -> SentObject {
    SentObject {
        name: name.into(),
        version_id: "v".into(),
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn an_item_is_made_once_per_thing_and_only_for_its_incarnation() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let a = s
        .backup_item("alpha", &g, ItemKind::Database, "managed-db")
        .unwrap();
    assert_eq!(
        s.backup_item("alpha", &g, ItemKind::Database, "managed-db")
            .unwrap(),
        a
    );
    assert_ne!(
        s.backup_item("alpha", &g, ItemKind::Disk, "managed-db")
            .unwrap(),
        a
    );
    assert_ne!(
        s.backup_item("alpha", &g, ItemKind::Database, "other")
            .unwrap(),
        a
    );
    let item = s.get_backup_item(&a).unwrap().unwrap();
    assert_eq!(
        (item.project_id.as_str(), item.tenant_id.as_deref()),
        ("alpha", Some("t"))
    );
    assert_eq!(item.retired_unix, None);

    assert!(
        s.backup_item("alpha", "not-its-generation", ItemKind::Database, "x")
            .is_err()
    );
    assert!(
        s.backup_item("nobody", &g, ItemKind::Database, "x")
            .is_err()
    );
    assert!(s.get_backup_item(&ItemId::random()).unwrap().is_none());
}

#[test]
fn a_delete_retires_every_item_in_the_same_transaction() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    project(&s, "beta", "t");
    let g = generation(&s, "alpha");
    let a = s
        .backup_item("alpha", &g, ItemKind::Database, "managed-db")
        .unwrap();
    let b = s.backup_item("alpha", &g, ItemKind::Disk, "data").unwrap();
    let other = s
        .backup_item(
            "beta",
            &generation(&s, "beta"),
            ItemKind::Database,
            "managed-db",
        )
        .unwrap();
    assert!(s.pending_retire_notes().unwrap().is_empty());

    s.tombstone_project("alpha").unwrap().unwrap();
    let mut pending = s.pending_retire_notes().unwrap();
    pending.sort();
    let mut want = vec![a, b];
    want.sort();
    assert_eq!(pending, want);
    assert!(
        s.get_backup_item(&a)
            .unwrap()
            .unwrap()
            .retired_unix
            .is_some()
    );
    assert!(
        s.get_backup_item(&other)
            .unwrap()
            .unwrap()
            .retired_unix
            .is_none()
    );
    // No item for the deleted incarnation, before or after the slug is free again.
    assert!(
        s.backup_item("alpha", &g, ItemKind::Database, "managed-db")
            .is_err()
    );
    s.clear_project_tombstone("alpha").unwrap();
    project(&s, "alpha", "t");
    let fresh = s
        .backup_item(
            "alpha",
            &generation(&s, "alpha"),
            ItemKind::Database,
            "managed-db",
        )
        .unwrap();
    assert_ne!(fresh, a);
    // The catalogue outlives the delete: old items are still listed.
    assert_eq!(s.list_backup_items("alpha").unwrap().len(), 3);
}

#[test]
fn the_plain_row_delete_retires_too() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let a = s
        .backup_item(
            "alpha",
            &generation(&s, "alpha"),
            ItemKind::Database,
            "managed-db",
        )
        .unwrap();
    assert!(s.delete_project("alpha").unwrap());
    assert_eq!(s.pending_retire_notes().unwrap(), vec![a]);
    assert!(!s.delete_project("alpha").unwrap());
}

#[test]
fn retiring_one_kind_leaves_the_rest_and_repeats_are_no_ops() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let db = s
        .backup_item("alpha", &g, ItemKind::Database, "managed-db")
        .unwrap();
    let disk = s.backup_item("alpha", &g, ItemKind::Disk, "data").unwrap();
    assert_eq!(
        s.retire_backup_items("alpha", Some(ItemKind::Database))
            .unwrap(),
        1
    );
    assert_eq!(
        s.retire_backup_items("alpha", Some(ItemKind::Database))
            .unwrap(),
        0
    );
    assert_eq!(s.pending_retire_notes().unwrap(), vec![db]);
    assert!(
        s.get_backup_item(&disk)
            .unwrap()
            .unwrap()
            .retired_unix
            .is_none()
    );
    // A new database after the drop is a new item.
    assert_ne!(
        s.backup_item("alpha", &g, ItemKind::Database, "managed-db")
            .unwrap(),
        db
    );
    assert_eq!(s.retire_backup_items("nobody", None).unwrap(), 0);
}

#[test]
fn a_sent_note_leaves_the_queue_and_only_retired_items_take_one() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let a = s
        .backup_item("alpha", &g, ItemKind::Database, "managed-db")
        .unwrap();
    assert!(s.record_retire_note_sent(&a, sent("t/1")).is_err());
    assert!(
        s.record_retire_note_sent(&ItemId::random(), sent("t/1"))
            .is_err()
    );
    s.retire_backup_items("alpha", None).unwrap();
    s.record_retire_note_sent(&a, sent("t/1")).unwrap();
    assert!(s.pending_retire_notes().unwrap().is_empty());
    assert_eq!(
        s.get_backup_item(&a).unwrap().unwrap().retire_note,
        Some(sent("t/1"))
    );
    // Sent again after a crash between upload and this row: harmless.
    s.record_retire_note_sent(&a, sent("t/2")).unwrap();
}

#[test]
fn copies_are_recorded_in_taken_order() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let a = s
        .backup_item(
            "alpha",
            &generation(&s, "alpha"),
            ItemKind::Database,
            "managed-db",
        )
        .unwrap();
    assert!(s.list_backup_copies(&a).unwrap().is_empty());
    s.record_backup_copy(&a, sent("r/b"), 20).unwrap();
    s.record_backup_copy(&a, sent("r/a"), 10).unwrap();
    s.record_backup_copy(&a, sent("r/a"), 10).unwrap();
    let names: Vec<_> = s
        .list_backup_copies(&a)
        .unwrap()
        .into_iter()
        .map(|c| (c.taken_unix, c.record.name))
        .collect();
    assert_eq!(names, [(10, "r/a".to_string()), (20, "r/b".to_string())]);
    assert!(
        s.record_backup_copy(&ItemId::random(), sent("r/c"), 1)
            .is_err()
    );
}

#[test]
fn copies_per_day_are_bounded_per_item_and_per_tenant() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let a = s
        .backup_item(
            "alpha",
            &generation(&s, "alpha"),
            ItemKind::Database,
            "managed-db",
        )
        .unwrap();
    assert!(s.may_send_backup_copy(&a, 2).unwrap());
    s.record_backup_copy(&a, sent("r/1"), now()).unwrap();
    assert!(s.may_send_backup_copy(&a, 2).unwrap());
    s.record_backup_copy(&a, sent("r/2"), now()).unwrap();
    assert!(!s.may_send_backup_copy(&a, 2).unwrap(), "two a day");
    // An old copy doesn't count.
    project(&s, "beta", "u");
    let b = s
        .backup_item(
            "beta",
            &generation(&s, "beta"),
            ItemKind::Database,
            "managed-db",
        )
        .unwrap();
    s.record_backup_copy(&b, sent("r/old"), now() - 2 * 24 * 3600)
        .unwrap();
    assert!(s.may_send_backup_copy(&b, 1).unwrap());

    // Deleting and recreating the project buys the tenant nothing.
    s.tombstone_project("alpha").unwrap();
    assert!(
        !s.may_send_backup_copy(&a, 2).unwrap(),
        "a retired item gets no copy"
    );
    s.clear_project_tombstone("alpha").unwrap();
    project(&s, "alpha", "t");
    let again = s
        .backup_item(
            "alpha",
            &generation(&s, "alpha"),
            ItemKind::Database,
            "managed-db",
        )
        .unwrap();
    assert!(!s.may_send_backup_copy(&again, 2).unwrap());
    assert!(!s.may_send_backup_copy(&ItemId::random(), 2).unwrap());
}

#[test]
fn the_control_store_clock_round_trips() {
    let (s, _d) = store();
    assert_eq!(s.control_store_sent_unix().unwrap(), None);
    s.record_control_store_sent(5).unwrap();
    s.record_control_store_sent(6).unwrap();
    assert_eq!(s.control_store_sent_unix().unwrap(), Some(6));
}

#[test]
fn the_confirmed_index_seq_only_rises_and_goes_with_the_project() {
    let (s, _d) = store();
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), None);
    assert_eq!(s.record_index_backup_confirmed("alpha", 0).unwrap(), 0);
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), Some(0));
    assert_eq!(s.record_index_backup_confirmed("alpha", 9).unwrap(), 9);
    assert_eq!(
        s.record_index_backup_confirmed("alpha", 3).unwrap(),
        9,
        "never backwards"
    );
    assert_eq!(s.record_index_backup_confirmed("alpha", 9).unwrap(), 9);
    assert_eq!(
        s.record_index_backup_confirmed("alpha", u64::MAX).unwrap(),
        u64::MAX
    );
    assert_eq!(s.confirmed_index_seq("beta").unwrap(), None);
    s.delete_index_backup_confirmed("alpha").unwrap();
    s.delete_index_backup_confirmed("alpha").unwrap();
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), None);
}

#[test]
fn the_opt_in_is_set_on_the_stored_row() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    assert!(!s.get_project("alpha").unwrap().unwrap().offsite_backup);
    assert!(s.set_project_offsite_backup("alpha", true).unwrap());
    assert!(s.get_project("alpha").unwrap().unwrap().offsite_backup);
    assert!(s.set_project_offsite_backup("alpha", false).unwrap());
    assert!(!s.get_project("alpha").unwrap().unwrap().offsite_backup);
    assert!(!s.set_project_offsite_backup("nobody", true).unwrap());
    // A row from before the field reads back opted out.
    let legacy: Project = serde_json::from_str(
        r#"{"id":"x","name":"x","tenant_id":null,"current_version":null,"vm_ip":null}"#,
    )
    .unwrap();
    assert!(!legacy.offsite_backup);
}
