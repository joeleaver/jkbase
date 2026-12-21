use super::*;
use jkbase_backup::ItemKind;

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

/// A project with a deployed managed DB: (generation, incarnation).
fn with_db(s: &Store, id: &str) -> (String, String) {
    project(s, id, "t");
    s.set_deployed_tier(id, "colocated").unwrap();
    let i = s.db_incarnation(id).unwrap().unwrap();
    (i.project_generation, i.incarnation)
}

fn live_db_items(s: &Store, id: &str) -> usize {
    s.list_backup_items(id)
        .unwrap()
        .iter()
        .filter(|(_, i)| i.kind == ItemKind::Database && i.retired_unix.is_none())
        .count()
}

#[test]
fn a_deploy_mints_one_incarnation_and_redeploys_keep_it() {
    let (s, _d) = store();
    let (g, i) = with_db(&s, "alpha");
    assert_eq!(g, s.project_generation("alpha").unwrap().unwrap());
    s.set_deployed_tier("alpha", "colocated").unwrap();
    assert_eq!(s.db_incarnation("alpha").unwrap().unwrap().incarnation, i);
    let item = s.db_backup_item("alpha", &g, &i).unwrap();
    assert_eq!(s.db_backup_item("alpha", &g, &i).unwrap(), item);
    let row = s.get_backup_item(&item).unwrap().unwrap();
    assert_eq!(row.what, db_item_what(&i));
    // No project, no incarnation (and no error: the tier stamp is best-effort).
    s.set_deployed_tier("nobody", "colocated").unwrap();
    assert_eq!(s.db_incarnation("nobody").unwrap(), None);
}

#[test]
fn a_drop_retires_the_item_in_the_same_transaction_and_refuses_its_copies() {
    let (s, _d) = store();
    let (g, i) = with_db(&s, "alpha");
    let db = s.db_backup_item("alpha", &g, &i).unwrap();
    let mail = s.backup_item("alpha", &g, ItemKind::Mail, "mail").unwrap();

    // One call, one transaction: once it returns there is no state where the database is
    // gone but its item still live — so no crash can leave one.
    assert_eq!(s.record_db_dropped("alpha").unwrap(), 1);
    assert_eq!(s.db_incarnation("alpha").unwrap(), None);
    assert!(
        s.get_backup_item(&db)
            .unwrap()
            .unwrap()
            .retired_unix
            .is_some()
    );
    assert_eq!(s.pending_retire_notes().unwrap(), vec![db]);
    assert!(
        s.get_backup_item(&mail)
            .unwrap()
            .unwrap()
            .retired_unix
            .is_none()
    );

    // A copy taken before the drop is refused, not revived under a fresh item.
    assert!(s.db_backup_item("alpha", &g, &i).is_err());
    assert_eq!(live_db_items(&s, "alpha"), 0);
    assert_eq!(
        s.record_db_dropped("alpha").unwrap(),
        0,
        "repeats are no-ops"
    );
    assert_eq!(s.record_db_dropped("nobody").unwrap(), 0);
}

#[test]
fn a_new_database_after_a_drop_is_a_new_item() {
    let (s, _d) = store();
    let (g, old) = with_db(&s, "alpha");
    let first = s.db_backup_item("alpha", &g, &old).unwrap();
    s.record_db_dropped("alpha").unwrap();
    s.set_deployed_tier("alpha", "dedicated").unwrap();
    let new = s.db_incarnation("alpha").unwrap().unwrap().incarnation;
    assert_ne!(new, old);
    let second = s.db_backup_item("alpha", &g, &new).unwrap();
    assert_ne!(second, first);
    assert!(s.db_backup_item("alpha", &g, &old).is_err());
    assert_eq!(live_db_items(&s, "alpha"), 1);
}

#[test]
fn a_copy_of_another_project_incarnation_is_refused() {
    let (s, _d) = store();
    let (g, i) = with_db(&s, "alpha");
    assert!(
        s.db_backup_item("alpha", "an-older-generation", &i)
            .is_err()
    );
    assert!(s.db_backup_item("alpha", &g, "made-up").is_err());
    assert!(s.db_backup_item("nobody", &g, &i).is_err());
    assert!(s.list_backup_items("alpha").unwrap().is_empty());
}

#[test]
fn a_project_delete_forgets_the_incarnation_with_the_row() {
    let (s, _d) = store();
    let (g, i) = with_db(&s, "alpha");
    let db = s.db_backup_item("alpha", &g, &i).unwrap();
    s.tombstone_project("alpha").unwrap().unwrap();
    assert!(
        s.get_backup_item(&db)
            .unwrap()
            .unwrap()
            .retired_unix
            .is_some()
    );
    let txn = s.db.begin_read().unwrap();
    assert!(
        txn.open_table(DB_INCARNATIONS)
            .unwrap()
            .get("alpha")
            .unwrap()
            .is_none()
    );
    drop(txn);
    s.clear_project_tombstone("alpha").unwrap();
    project(&s, "alpha", "t");
    assert_eq!(
        s.db_incarnation("alpha").unwrap(),
        None,
        "a recreated slug starts without one"
    );

    with_db(&s, "beta");
    assert!(s.delete_project("beta").unwrap());
    let txn = s.db.begin_read().unwrap();
    assert!(
        txn.open_table(DB_INCARNATIONS)
            .unwrap()
            .get("beta")
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_stale_row_from_an_earlier_generation_matches_nothing() {
    let (s, _d) = store();
    let (_, old) = with_db(&s, "alpha");
    // A row left behind (as if the delete's cleanup were skipped) for a recreated slug.
    let txn = s.db.begin_write().unwrap();
    txn.open_table(PROJECTS).unwrap().remove("alpha").unwrap();
    txn.commit().unwrap();
    project(&s, "alpha", "t");
    let txn = s.db.begin_write().unwrap();
    let stale = DbIncarnation {
        project_generation: "gone".into(),
        incarnation: old.clone(),
    };
    txn.open_table(DB_INCARNATIONS)
        .unwrap()
        .insert("alpha", serde_json::to_vec(&stale).unwrap().as_slice())
        .unwrap();
    txn.commit().unwrap();
    assert_eq!(s.db_incarnation("alpha").unwrap(), None);
    s.set_deployed_tier("alpha", "colocated").unwrap();
    assert_ne!(s.db_incarnation("alpha").unwrap().unwrap().incarnation, old);
}

#[test]
fn open_backfills_databases_deployed_before_incarnations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.redb");
    {
        let s = Store::open(&path).unwrap();
        project(&s, "alpha", "t");
        project(&s, "beta", "t");
        // A tier stamped by an older binary: no incarnation minted with it.
        let txn = s.db.begin_write().unwrap();
        txn.open_table(DB_DEPLOYED_TIER)
            .unwrap()
            .insert("alpha", b"dedicated".as_slice())
            .unwrap();
        txn.commit().unwrap();
        assert_eq!(s.db_incarnation("alpha").unwrap(), None);
    }
    let s = Store::open(&path).unwrap();
    let i = s.db_incarnation("alpha").unwrap().unwrap();
    assert_eq!(
        i.project_generation,
        s.project_generation("alpha").unwrap().unwrap()
    );
    assert_eq!(
        s.db_incarnation("beta").unwrap(),
        None,
        "no database, no incarnation"
    );
    drop(s);
    let s = Store::open(&path).unwrap();
    assert_eq!(s.db_incarnation("alpha").unwrap(), Some(i), "minted once");
}
