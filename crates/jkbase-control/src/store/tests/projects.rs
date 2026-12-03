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
fn writes_never_change_or_take_the_generation_from_the_caller() {
    let (store, _p) = tmp_db();
    project(&store, "foo", "t");
    let g = store.project_generation("foo").unwrap().unwrap();
    // A stale copy (no generation) and a forged one both keep the stored value.
    let mut p = store.get_project("foo").unwrap().unwrap();
    p.generation = None;
    p.current_version = Some(3);
    store.update_project(&p).unwrap();
    p.generation = Some("forged".into());
    store.update_project(&p).unwrap();
    let back = store.get_project("foo").unwrap().unwrap();
    assert_eq!(back.generation.as_deref(), Some(g.as_str()));
    assert_eq!(back.current_version, Some(3), "the rest of the write lands");
    // Nor can create_project's caller pick one for a new row.
    store
        .create_project(&Project { id: "bar".into(), generation: Some("forged".into()), ..p })
        .unwrap();
    assert_ne!(store.project_generation("bar").unwrap().as_deref(), Some("forged"));
}

#[test]
fn legacy_project_gets_a_stable_generation() {
    let (store, _p) = tmp_db();
    // A row written before generations existed.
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
