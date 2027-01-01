use super::*;

#[test]
fn vm_allocation_new_fields_back_compat() {
    // An allocation persisted before host_id/placement_epoch existed must
    // deserialize with those fields defaulted (empty host, epoch 0).
    let old = r#"{"project_id":"p","ip":"172.16.0.2","tap_device":"jktap-p","mac":"AA:BB:CC:00:00:02"}"#;
    let a: VmAllocation = serde_json::from_str(old).unwrap();
    assert_eq!(a.project_id, "p");
    assert_eq!(a.host_id, "", "host_id defaults empty");
    assert_eq!(a.placement_epoch, 0, "placement_epoch defaults 0");
    // New values round-trip through JSON.
    let mut a2 = a.clone();
    a2.host_id = "host-a".into();
    a2.placement_epoch = 7;
    let back: VmAllocation =
        serde_json::from_str(&serde_json::to_string(&a2).unwrap()).unwrap();
    assert_eq!(back.host_id, "host-a");
    assert_eq!(back.placement_epoch, 7);
}

#[test]
fn generation_is_minted_on_create_and_fresh_after_delete_recreate() {
    let (store, _p) = tmp_db();
    project(&store, "foo", "tenant-a");
    let g1 = store.project_generation("foo").unwrap().expect("minted at create");
    assert_eq!(g1.len(), 32, "128 bits, hex");
    assert_eq!(store.project_generation("foo").unwrap().as_deref(), Some(g1.as_str()));

    store.delete_project("foo").unwrap();
    assert_eq!(store.project_generation("foo").unwrap(), None, "a missing project has none");
    project(&store, "foo", "tenant-b");
    let g2 = store.project_generation("foo").unwrap().unwrap();
    assert_ne!(g1, g2, "a recreated slug never inherits the old generation");
}

#[test]
fn create_never_takes_the_generation_from_the_caller() {
    let (store, _p) = tmp_db();
    project(&store, "foo", "t");
    let p = store.get_project("foo").unwrap().unwrap();
    store
        .create_project(&Project { id: "bar".into(), generation: Some("forged".into()), ..p })
        .unwrap();
    let g = store.project_generation("bar").unwrap().unwrap();
    assert_ne!(g, "forged");
    assert_eq!(g.len(), 32, "minted, 128 bits hex");
}

#[test]
fn create_on_an_existing_row_is_refused_and_leaves_it_unchanged() {
    let (store, _p) = tmp_db();
    project(&store, "foo", "tenant-a");
    let mut before = store.get_project("foo").unwrap().unwrap();
    before.current_version = Some(3);
    store.update_project(&before).unwrap();

    // Another registration of the slug — carrying the stored generation or not — never lands:
    // an upsert would hand tenant B tenant A's incarnation (and its build caches).
    for generation in [None, before.generation.clone()] {
        let err = store
            .create_project(&Project {
                tenant_id: Some("tenant-b".into()),
                current_version: None,
                generation,
                ..before.clone()
            })
            .unwrap_err();
        assert!(is_project_exists(&err));
        assert_eq!(err.downcast_ref::<ProjectExists>(), Some(&ProjectExists { id: "foo".into() }));
        assert!(!is_project_write_conflict(&err));
    }
    let after = store.get_project("foo").unwrap().unwrap();
    assert_eq!(after.tenant_id.as_deref(), Some("tenant-a"));
    assert_eq!(after.current_version, Some(3));
    assert_eq!(after.generation, before.generation);
    assert!(!is_project_exists(&anyhow::anyhow!("io")));
}

#[test]
fn update_of_the_same_incarnation_lands() {
    let (store, _p) = tmp_db();
    project(&store, "foo", "t");
    let g = store.project_generation("foo").unwrap().unwrap();
    let p = store.get_project("foo").unwrap().unwrap();
    store.activate_version(&p, 3).unwrap();
    // The same copy names the row again (no hidden version bump), and puts nothing of itself back.
    let hosts = vec!["docs.example.com".to_string()];
    store.set_project_domains(&p, hosts.clone()).unwrap();
    store
        .set_project_state(&p, ProjectState::Hibernated)
        .unwrap();
    let back = store.get_project("foo").unwrap().unwrap();
    assert_eq!(back.current_version, Some(3));
    assert_eq!(back.state, ProjectState::Hibernated);
    assert_eq!(back.domains, hosts);
    assert_eq!(back.generation.as_deref(), Some(g.as_str()), "unchanged by updates");
}

#[test]
fn stale_update_after_delete_is_refused_and_does_not_resurrect() {
    let (store, _p) = tmp_db();
    project(&store, "foo", "tenant-a");
    let stale = store.get_project("foo").unwrap().unwrap();
    store.delete_project("foo").unwrap();
    let err = store
        .set_project_state(&stale, ProjectState::Hibernated)
        .unwrap_err();
    assert!(is_project_write_conflict(&err));
    assert_eq!(
        err.downcast_ref::<ProjectWriteConflict>(),
        Some(&ProjectWriteConflict::Deleted { id: "foo".into() })
    );
    assert!(store.get_project("foo").unwrap().is_none(), "the row stays gone");
}

#[test]
fn stale_update_after_delete_and_recreate_is_refused() {
    let (store, _p) = tmp_db();
    project(&store, "foo", "tenant-a");
    let stale = store.get_project("foo").unwrap().unwrap();
    store.delete_project("foo").unwrap();
    project(&store, "foo", "tenant-b");
    let g_b = store.project_generation("foo").unwrap().unwrap();
    let err = store
        .set_project_state(&stale, ProjectState::Hibernated)
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<ProjectWriteConflict>(),
        Some(&ProjectWriteConflict::Superseded { id: "foo".into() })
    );
    let back = store.get_project("foo").unwrap().unwrap();
    assert_eq!(back.tenant_id.as_deref(), Some("tenant-b"), "B keeps its slug");
    assert_eq!(back.state, ProjectState::Stopped, "nothing of A's write landed");
    assert_eq!(back.generation.as_deref(), Some(g_b.as_str()));
}

#[test]
fn update_with_a_missing_or_forged_generation_is_refused() {
    let (store, _p) = tmp_db();
    project(&store, "foo", "t");
    let mut p = store.get_project("foo").unwrap().unwrap();
    for forged in [None, Some("forged".to_string())] {
        p.generation = forged;
        let err = store.activate_version(&p, 9).unwrap_err();
        assert!(is_project_write_conflict(&err));
    }
    assert_eq!(store.get_project("foo").unwrap().unwrap().current_version, None);
    // A plain store failure is not a conflict.
    assert!(!is_project_write_conflict(&anyhow::anyhow!("io")));
}

#[test]
fn open_backfills_legacy_generations_so_copies_can_update() {
    let (store, path) = tmp_db();
    // A row written before generations existed.
    let legacy = r#"{"id":"old","name":"old","tenant_id":"t","current_version":4,"state":"active","vm_ip":null,"domains":[]}"#;
    {
        let txn = store.db.begin_write().unwrap();
        txn.open_table(PROJECTS).unwrap().insert("old", legacy.as_bytes()).unwrap();
        txn.commit().unwrap();
    }
    drop(store);
    let store = Store::open(&path).unwrap();
    let p = store.get_project("old").unwrap().unwrap();
    let g = p.generation.clone().expect("backfilled at open");
    assert_eq!(store.project_generation("old").unwrap().as_deref(), Some(g.as_str()));
    assert_eq!(p.current_version, Some(4), "rest of the row untouched");
    store
        .set_project_state(&p, ProjectState::Hibernated)
        .unwrap();
    // Re-opening doesn't re-mint.
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.project_generation("old").unwrap().as_deref(), Some(g.as_str()));
}

#[test]
fn legacy_project_written_after_open_gets_a_stable_generation() {
    let (store, _p) = tmp_db();
    // A legacy row that `open`'s backfill never saw (the lazy path in project_generation).
    let legacy = r#"{"id":"old","name":"old","tenant_id":"t","current_version":4,"state":"active","vm_ip":null,"domains":[]}"#;
    {
        let txn = store.db.begin_write().unwrap();
        txn.open_table(PROJECTS).unwrap().insert("old", legacy.as_bytes()).unwrap();
        txn.commit().unwrap();
    }
    assert_eq!(store.get_project("old").unwrap().unwrap().generation, None);
    let g = store.project_generation("old").unwrap().expect("minted lazily");
    assert_eq!(store.project_generation("old").unwrap().as_deref(), Some(g.as_str()), "stable");
    let p = store.get_project("old").unwrap().unwrap();
    assert_eq!(p.generation.as_deref(), Some(g.as_str()), "persisted");
    assert_eq!(p.current_version, Some(4), "rest of the row untouched");
}

/// `take_snapshot_meta` hands the record back exactly once: the second take (and any read) finds
/// nothing, so a wake that consumed it can never restore the same snapshot twice.
#[test]
fn take_snapshot_meta_returns_the_record_once() {
    let (store, _p) = tmp_db();
    let snap = SnapshotMeta {
        project_id: "p".into(),
        snapshot_path: "/s".into(),
        mem_file_path: "/m".into(),
        created_at: 1,
        vcpu_count: 1,
        mem_size_mib: 1024,
        base_rootfs_hash: None,
        rootfs_hash_v2: None,
        deployment_version: Some(2),
        unconfirmed: false,
    };
    store.save_snapshot_meta(&snap).unwrap();
    let taken = store.take_snapshot_meta("p").unwrap().expect("first take");
    assert_eq!(taken.snapshot_path, "/s");
    assert!(store.take_snapshot_meta("p").unwrap().is_none());
    assert!(store.get_snapshot_meta("p").unwrap().is_none());
}

/// The two servers of an update and of its undoing read each other's records: an older one, whose record
/// ended with these fields, finds a newer one unstamped, and boots cold.
#[test]
fn a_snapshot_record_is_read_across_versions() {
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Earlier {
        project_id: String,
        snapshot_path: String,
        mem_file_path: String,
        created_at: u64,
        vcpu_count: u32,
        mem_size_mib: u32,
        #[serde(default)]
        base_rootfs_hash: Option<String>,
        #[serde(default)]
        deployment_version: Option<u64>,
    }
    let newer = SnapshotMeta {
        project_id: "p".into(),
        snapshot_path: "/s".into(),
        mem_file_path: "/m".into(),
        created_at: 1,
        vcpu_count: 1,
        mem_size_mib: 1024,
        base_rootfs_hash: None,
        rootfs_hash_v2: Some("a".repeat(64)),
        deployment_version: Some(2),
        unconfirmed: false,
    };
    let read: Earlier = serde_json::from_slice(&serde_json::to_vec(&newer).unwrap()).unwrap();
    assert_eq!((read.base_rootfs_hash, read.deployment_version), (None, Some(2)));

    let earlier = Earlier { base_rootfs_hash: Some("b".repeat(64)), ..read_back(&newer) };
    let read: SnapshotMeta = serde_json::from_slice(&serde_json::to_vec(&earlier).unwrap()).unwrap();
    assert_eq!(read.rootfs_hash_v2, None);
    assert_eq!(read.rootfs_hashes().collect::<Vec<_>>(), ["b".repeat(64)]);

    fn read_back(meta: &SnapshotMeta) -> Earlier {
        serde_json::from_slice(&serde_json::to_vec(meta).unwrap()).unwrap()
    }
}

/// An unparseable record is removed and reported absent (a cold boot), never left in place to
/// fail every later wake.
#[test]
fn take_snapshot_meta_removes_an_unparseable_record() {
    let (store, _p) = tmp_db();
    {
        let txn = store.db.begin_write().unwrap();
        txn.open_table(SNAPSHOTS).unwrap().insert("p", b"not json".as_slice()).unwrap();
        txn.commit().unwrap();
    }
    assert!(store.take_snapshot_meta("p").unwrap().is_none());
    let txn = store.db.begin_read().unwrap();
    assert!(txn.open_table(SNAPSHOTS).unwrap().get("p").unwrap().is_none(), "row removed");
}

fn new_project(id: &str, tenant: &str) -> Project {
    Project {
        id: id.to_string(),
        name: id.to_string(),
        tenant_id: Some(tenant.to_string()),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: Vec::new(),
        generation: None,
    }
}

fn refused_as_taken(store: &Store, id: &str, tenant: &str) -> bool {
    match store.create_project(&new_project(id, tenant)) {
        Ok(()) => false,
        Err(e) => is_project_exists(&e),
    }
}

#[test]
fn create_refuses_a_live_or_tombstoned_id_until_the_tombstone_clears() {
    let (store, _p) = tmp_db();
    store.create_project(&new_project("app", "t1")).unwrap();
    assert!(refused_as_taken(&store, "app", "t2"), "live id is taken");

    // Delete swaps the row for a tombstone in one step.
    let gone = store.tombstone_project("app").unwrap().expect("existed");
    assert_eq!(gone.tenant_id.as_deref(), Some("t1"));
    assert!(store.get_project("app").unwrap().is_none());
    assert!(store.project_id_taken("app").unwrap());
    assert!(
        refused_as_taken(&store, "app", "t2"),
        "a tombstoned id must not be re-registrable"
    );
    assert!(store.get_project("app").unwrap().is_none(), "the refusal wrote no row");

    // A failed attempt keeps it and records why.
    store.record_tombstone_failure("app", "disk busy").unwrap();
    let t = store.get_project_tombstone("app").unwrap().unwrap();
    assert_eq!(
        (t.failed_attempts, t.last_error.as_deref()),
        (1, Some("disk busy"))
    );
    assert_eq!(store.list_project_tombstones().unwrap(), vec![t]);

    assert!(store.clear_project_tombstone("app").unwrap());
    assert!(!store.project_id_taken("app").unwrap());
    store.create_project(&new_project("app", "t2")).unwrap();
}

#[test]
fn tombstoning_a_missing_project_writes_nothing() {
    let (store, _p) = tmp_db();
    assert!(store.tombstone_project("ghost").unwrap().is_none());
    assert!(store.get_project_tombstone("ghost").unwrap().is_none());
    // Recording a failure for an absent tombstone doesn't create one.
    store.record_tombstone_failure("ghost", "x").unwrap();
    assert!(!store.project_id_taken("ghost").unwrap());
}

/// A copy read before a tombstoning delete can't write back: the row is gone (`Deleted`), the
/// write doesn't resurrect it, and the tombstone keeps reserving the id. Once cleanup clears
/// the tombstone and another tenant registers the slug, the same copy is `Superseded` (the new
/// incarnation's fresh generation never matches the old one) and B's row is untouched.
#[test]
fn stale_update_across_a_tombstoned_delete_is_refused() {
    let (store, path) = tmp_db();
    store.create_project(&new_project("app", "t1")).unwrap();
    let stale = store.get_project("app").unwrap().unwrap();
    let g1 = stale.generation.clone().expect("minted at create");
    store.tombstone_project("app").unwrap().unwrap();

    let err = store
        .set_project_state(&stale, ProjectState::Hibernated)
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<ProjectWriteConflict>(),
        Some(&ProjectWriteConflict::Deleted { id: "app".into() })
    );
    assert!(store.get_project("app").unwrap().is_none(), "not resurrected");
    assert_eq!(store.project_generation("app").unwrap(), None);
    assert!(store.get_project_tombstone("app").unwrap().is_some(), "still reserved");

    // Re-opening (the generation backfill) neither sees the tombstone as a project nor mints one.
    drop(store);
    let store = Store::open(&path).unwrap();
    assert!(store.get_project("app").unwrap().is_none());
    assert!(store.project_id_taken("app").unwrap());

    store.clear_project_tombstone("app").unwrap();
    store.create_project(&new_project("app", "t2")).unwrap();
    let g2 = store.project_generation("app").unwrap().unwrap();
    assert_ne!(g1, g2, "a re-registered slug gets a fresh generation");
    let err = store
        .set_project_state(&stale, ProjectState::Hibernated)
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<ProjectWriteConflict>(),
        Some(&ProjectWriteConflict::Superseded { id: "app".into() })
    );
    let back = store.get_project("app").unwrap().unwrap();
    assert_eq!(back.tenant_id.as_deref(), Some("t2"));
    assert_eq!(back.state, ProjectState::Stopped);
}
