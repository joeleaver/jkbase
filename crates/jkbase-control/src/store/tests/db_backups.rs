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

fn project(store: &Store, id: &str, tenant: &str) -> String {
    let p = Project {
        id: id.into(),
        name: id.into(),
        tenant_id: Some(tenant.into()),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: Vec::new(),
        generation: None,
        offsite_backup: false,
    };
    store.create_project(&p).unwrap();
    store.project_generation(id).unwrap().unwrap()
}

fn placed<'a>(project_id: &'a str, generation: &'a str, backup_id: &'a str) -> PlacedBackup<'a> {
    PlacedBackup {
        project_id,
        generation,
        backup_id,
        record: "r/one",
        taken_unix: 1000,
        size_bytes: 7,
        summary: "from off-host",
    }
}

#[test]
fn a_placed_backup_is_the_projects_and_waits() {
    let (store, path) = tmp_db();
    let generation = project(&store, "p", "t");
    let row = store
        .place_db_backup(placed("p", &generation, "bkp_1_a"))
        .unwrap();
    assert_eq!(row.status, BackupStatus::Pending);
    assert_eq!(
        (row.tenant_id.as_str(), row.object_key.as_str()),
        ("t", "p/bkp_1_a.tar")
    );
    assert_eq!((row.created_at_ms, row.size_bytes), (1_000_000, 7));
    assert_eq!(
        store.list_db_backups("p").unwrap(),
        std::slice::from_ref(&row)
    );
    // Unfinished, it holds up no backup of the database there is.
    let fresh = PlacedBackup {
        taken_unix: auth::timestamp_ms() / 1000,
        ..placed("p", &generation, "bkp_1_a")
    };
    store.place_db_backup(fresh).unwrap();
    assert!(!store.has_active_backup("p").unwrap());

    let done = |id| store.set_db_backup_status("p", id, BackupStatus::Complete, 7, "");
    done("bkp_1_a").unwrap();
    assert!(
        store
            .get_db_backup("p", "bkp_1_a")
            .unwrap()
            .unwrap()
            .is_waiting()
    );
    store.record_db_restored("other", "bkp_1_a").unwrap();
    assert!(
        store
            .get_db_backup("p", "bkp_1_a")
            .unwrap()
            .unwrap()
            .is_waiting()
    );
    let before = auth::timestamp_ms();
    store.record_db_restored("p", "bkp_1_a").unwrap();
    let row = store.get_db_backup("p", "bkp_1_a").unwrap().unwrap();
    assert!(!row.is_waiting() && row.retained_from_ms() >= before);
    // Placed again, it waits again.
    store
        .place_db_backup(placed("p", &generation, "bkp_1_a"))
        .unwrap();
    assert!(
        store
            .get_db_backup("p", "bkp_1_a")
            .unwrap()
            .unwrap()
            .is_waiting()
    );
    assert_eq!(store.list_db_backups("p").unwrap().len(), 1);

    // One taken here is none of this.
    let own = store.create_db_backup_auto("p", "t").unwrap();
    store.record_db_restored("p", &own.backup_id).unwrap();
    store.record_db_restored("p", "none").unwrap();
    assert_eq!(store.get_db_backup("p", &own.backup_id).unwrap(), Some(own));
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_backup_is_placed_only_for_the_project_it_was_picked_for() {
    let (store, path) = tmp_db();
    let generation = project(&store, "p", "t");
    let other = project(&store, "q", "t2");
    let refused = |b: PlacedBackup<'_>, why: &str| {
        let e = store.place_db_backup(b).unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
    };
    refused(placed("none", &generation, "bkp_1_a"), "no project");
    refused(placed("p", &other, "bkp_1_a"), "re-registered");
    let own = store.create_db_backup_auto("p", "t").unwrap().backup_id;
    refused(placed("p", &generation, &own), "another backup's");
    store
        .place_db_backup(placed("p", &generation, "bkp_1_a"))
        .unwrap();
    refused(placed("q", &other, "bkp_1_a"), "another backup's");
    let differs = PlacedBackup {
        record: "r/two",
        ..placed("p", &generation, "bkp_1_a")
    };
    refused(differs, "another backup's");
    assert!(store.list_db_backups("q").unwrap().is_empty());
    let _ = std::fs::remove_file(path);
}

/// It takes no place under the cap, and is placed however full that is.
#[test]
fn a_waiting_backup_does_not_count() {
    let (store, path) = tmp_db();
    let generation = project(&store, "p", "t");
    store
        .place_db_backup(placed("p", &generation, "bkp_1_a"))
        .unwrap();
    for _ in 0..Store::MAX_DB_BACKUPS_PER_PROJECT {
        store.create_db_backup_auto("p", "t").unwrap();
    }
    store.create_db_backup_auto("p", "t").unwrap_err();
    store
        .place_db_backup(placed("p", &generation, "bkp_1_b"))
        .unwrap();
    let own = store.list_db_backups("p").unwrap().remove(0);
    store.delete_db_backup("p", &own.backup_id).unwrap();
    // Once restored it does.
    store.record_db_restored("p", "bkp_1_a").unwrap();
    store.create_db_backup_auto("p", "t").unwrap_err();
    let _ = std::fs::remove_file(path);
}

/// Rows from before backups were placed read as they did, and are written as they were.
#[test]
fn a_backup_taken_here_is_stored_as_before() {
    let old = r#"{"backup_id":"b","project_id":"p","tenant_id":"t","created_at_ms":1,"size_bytes":2,"object_key":"p/b.tar","manifest_summary":"","status":"#;
    let status = serde_json::to_string(&BackupStatus::Complete).unwrap();
    let old = format!("{old}{status}}}");
    let row: DbBackup = serde_json::from_str(&old).unwrap();
    assert!(row.off_host.is_none() && !row.is_waiting());
    assert_eq!(serde_json::to_string(&row).unwrap(), old);
}
