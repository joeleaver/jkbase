use super::*;

fn project(store: &Store, id: &str) -> Project {
    store
        .create_project(&Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some("t1".into()),
            current_version: Some(1),
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    store.get_project(id).unwrap().unwrap()
}

#[test]
fn every_activation_gets_a_fresh_id() {
    let (store, _path) = tmp_db();
    let p = project(&store, "a");
    let first = store.record_served_deployment(&p, 1).unwrap();
    let again = store.record_served_deployment(&p, 1).unwrap();
    assert_ne!(
        first.deployment_id, again.deployment_id,
        "same version, new activation"
    );
    assert_eq!(store.get_served_deployment("a").unwrap(), Some(again));
}

#[test]
fn needs_redeploy_drops_the_entry_in_the_same_write() {
    let (store, _path) = tmp_db();
    let mut p = project(&store, "a");
    project(&store, "b");
    store.record_served_deployment(&p, 1).unwrap();
    let b = store.get_project("b").unwrap().unwrap();
    let kept = store.record_served_deployment(&b, 1).unwrap();

    p.state = ProjectState::Hibernated;
    store.update_project(&p).unwrap();
    assert!(
        store.get_served_deployment("a").unwrap().is_some(),
        "hibernated still serves"
    );

    p.state = ProjectState::NeedsRedeploy;
    store.update_project(&p).unwrap();
    assert_eq!(store.get_served_deployment("a").unwrap(), None);
    assert_eq!(
        store.list_served_deployments().unwrap(),
        vec![("b".to_string(), kept)]
    );
}

#[test]
fn delete_drops_the_entry_and_a_stale_incarnation_cannot_write_one() {
    let (store, _path) = tmp_db();
    let old = project(&store, "a");
    store.record_served_deployment(&old, 1).unwrap();

    store.tombstone_project("a").unwrap().unwrap();
    assert_eq!(store.get_served_deployment("a").unwrap(), None);
    let e = store.record_served_deployment(&old, 2).unwrap_err();
    assert!(is_project_write_conflict(&e), "deleted: {e}");
    assert_eq!(store.get_served_deployment("a").unwrap(), None);

    // The slug's next owner: the old incarnation's copy is refused, the new one writes.
    store.clear_project_tombstone("a").unwrap();
    let new = project(&store, "a");
    let e = store.record_served_deployment(&old, 2).unwrap_err();
    assert!(is_project_write_conflict(&e), "superseded: {e}");
    assert_eq!(store.get_served_deployment("a").unwrap(), None);
    store.record_served_deployment(&new, 1).unwrap();

    // The row-only delete drops it as well.
    store.delete_project("a").unwrap();
    assert_eq!(store.get_served_deployment("a").unwrap(), None);
}

#[test]
fn an_entry_lands_only_for_the_version_the_row_serves() {
    let (store, _path) = tmp_db();
    let mut p = project(&store, "a");
    let e = store.record_served_deployment(&p, 2).unwrap_err();
    assert!(e.downcast_ref::<NotServing>().is_some(), "{e}");
    assert_eq!(store.get_served_deployment("a").unwrap(), None);

    // A row that moves `current_version` off the entry drops it in the same write.
    let v1 = store.record_served_deployment(&p, 1).unwrap();
    p.current_version = Some(2);
    store.update_project(&p).unwrap();
    assert_eq!(store.get_served_deployment("a").unwrap(), None);
    // And the old entry can't be put back until the row is on its version again.
    let e = store.put_served_deployment(&p, &v1).unwrap_err();
    assert!(e.downcast_ref::<NotServing>().is_some(), "{e}");
    p.current_version = Some(1);
    store.update_project(&p).unwrap();
    store.put_served_deployment(&p, &v1).unwrap();
    assert_eq!(store.get_served_deployment("a").unwrap(), Some(v1));
}

/// Review (PR #191): a restart must never rebuild an entry for a version `live` has left. The
/// boot read deletes every row its project doesn't serve, so the next read can't revive it.
#[test]
fn the_boot_read_deletes_stale_rows() {
    let (store, _path) = tmp_db();
    let ok = project(&store, "ok");
    let kept = store.record_served_deployment(&ok, 1).unwrap();
    let mut moved = project(&store, "moved");
    let mut stopped = project(&store, "stopped");
    let row = |version| ServedDeployment {
        deployment_id: "d".into(),
        version,
        activated_at: 1,
    };
    // Rows an older build, or a path that skipped the withdrawal, could have left behind.
    let raw = |id: &str, bytes: &[u8]| {
        let txn = store.db.begin_write().unwrap();
        txn.open_table(SERVED_DEPLOYMENTS)
            .unwrap()
            .insert(id, bytes)
            .unwrap();
        txn.commit().unwrap();
    };
    moved.current_version = Some(2);
    store.update_project(&moved).unwrap();
    raw("moved", &serde_json::to_vec(&row(1)).unwrap());
    stopped.state = ProjectState::Stopped;
    store.update_project(&stopped).unwrap();
    raw("stopped", &serde_json::to_vec(&row(1)).unwrap());
    raw("gone", &serde_json::to_vec(&row(1)).unwrap());
    raw("garbled", b"not json");

    let rebuilt = store.prune_stale_served_deployments().unwrap();
    assert_eq!(rebuilt, vec![("ok".to_string(), kept.clone())]);
    assert_eq!(
        store.list_served_deployments().unwrap(),
        vec![("ok".to_string(), kept)],
        "deleted, not just skipped"
    );
}
