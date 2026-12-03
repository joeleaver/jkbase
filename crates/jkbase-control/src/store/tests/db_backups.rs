use super::*;

#[test]
fn db_backup_catalog_two_phase_scope_and_teardown() {
    let (store, path) = tmp_db();
    // A pending backup for proj-a, and one for a same-prefix slug proj-a2.
    let a = store
        .create_db_backup("proj-a", "t-a", "bkp_1_aa", "proj-a/bkp_1_aa.tar")
        .unwrap();
    assert_eq!(a.status, BackupStatus::Pending);
    assert_eq!(a.size_bytes, 0);
    let keep = store
        .create_db_backup("proj-a2", "t-a2", "bkp_9_zz", "proj-a2/bkp_9_zz.tar")
        .unwrap();

    // Cross-project resolution is refused ([RB6]): the id only resolves under its project.
    assert!(store.get_db_backup("proj-a", "bkp_9_zz").unwrap().is_none());
    assert!(
        store
            .get_db_backup("proj-a2", "bkp_9_zz")
            .unwrap()
            .is_some()
    );

    // Two-phase: flip to Complete with size + summary.
    store
        .set_db_backup_status("proj-a", "bkp_1_aa", BackupStatus::Complete, 4096, "2 ssts")
        .unwrap();
    let done = store.get_db_backup("proj-a", "bkp_1_aa").unwrap().unwrap();
    assert_eq!(done.status, BackupStatus::Complete);
    assert_eq!(done.size_bytes, 4096);
    assert_eq!(done.manifest_summary, "2 ssts");

    // A status update scoped to the wrong project is a no-op (doesn't touch the row).
    store
        .set_db_backup_status("proj-a2", "bkp_1_aa", BackupStatus::Failed, 0, "")
        .unwrap();
    assert_eq!(
        store
            .get_db_backup("proj-a", "bkp_1_aa")
            .unwrap()
            .unwrap()
            .status,
        BackupStatus::Complete
    );

    // Teardown purges only the target project (':' boundary is exact) and returns the rows.
    let removed = store.delete_all_db_backups("proj-a").unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].object_key, "proj-a/bkp_1_aa.tar");
    assert!(store.list_db_backups("proj-a").unwrap().is_empty());
    assert!(
        store
            .get_db_backup("proj-a2", &keep.backup_id)
            .unwrap()
            .is_some(),
        "prefix boundary: proj-a2 must survive"
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn db_backup_cap_enforced_per_project() {
    let (store, path) = tmp_db();
    for i in 0..Store::MAX_DB_BACKUPS_PER_PROJECT {
        store
            .create_db_backup(
                "capproj",
                "t",
                &format!("bkp_{i}_x"),
                &format!("capproj/{i}.tar"),
            )
            .unwrap();
    }
    assert!(
        store
            .create_db_backup("capproj", "t", "bkp_over_x", "capproj/over.tar")
            .is_err()
    );
    // A different project is unaffected.
    assert!(
        store
            .create_db_backup("other", "t", "bkp_ok_x", "other/ok.tar")
            .is_ok()
    );
    let _ = std::fs::remove_file(path);
}
