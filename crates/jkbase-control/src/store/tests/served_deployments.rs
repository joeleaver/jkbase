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
    let kept = store.record_served_deployment(&b, 3).unwrap();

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
