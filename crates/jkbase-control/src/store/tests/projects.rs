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

fn project(id: &str, tenant: &str) -> Project {
    Project {
        id: id.to_string(),
        name: id.to_string(),
        tenant_id: Some(tenant.to_string()),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: Vec::new(),
    }
}

#[test]
fn register_refuses_a_live_or_tombstoned_id_until_the_tombstone_clears() {
    let (store, _p) = tmp_db();
    assert!(store.register_project(&project("app", "t1")).unwrap());
    assert!(
        !store.register_project(&project("app", "t2")).unwrap(),
        "live id is taken"
    );

    // Delete swaps the row for a tombstone in one step.
    let gone = store.tombstone_project("app").unwrap().expect("existed");
    assert_eq!(gone.tenant_id.as_deref(), Some("t1"));
    assert!(store.get_project("app").unwrap().is_none());
    assert!(store.project_id_taken("app").unwrap());
    assert!(
        !store.register_project(&project("app", "t2")).unwrap(),
        "a tombstoned id must not be re-registrable"
    );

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
    assert!(store.register_project(&project("app", "t2")).unwrap());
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
