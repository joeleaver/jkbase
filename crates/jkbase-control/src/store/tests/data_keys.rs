use super::*;
use jkbase_seal::{DataKeyId, HostKey, Identity, ObjectId};

/// Register `id` and return its generation.
fn project(store: &Store, id: &str) -> String {
    store
        .create_project(&Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    store.project_generation(id).unwrap().unwrap()
}

fn same_key(a: &jkbase_seal::DataKey, b: &jkbase_seal::DataKey) -> bool {
    let id = ObjectId::from_bytes([5; 16]);
    a.object_key(&id) == b.object_key(&id)
}

#[test]
fn a_new_key_is_pending_until_confirmed_then_unwraps() {
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    let g = project(&store, "alpha");
    assert!(matches!(
        store.project_data_key("alpha", &g, &host).unwrap(),
        DataKeyState::Missing
    ));

    let DataKeyState::Pending { key_id } = store
        .ensure_project_data_key("alpha", &g, &host, &recovery.to_public())
        .unwrap()
    else {
        panic!("a fresh key must start pending");
    };
    // Idempotent: the same key, still pending, and never handed out.
    assert!(matches!(
        store.ensure_project_data_key("alpha", &g, &host, &recovery.to_public()).unwrap(),
        DataKeyState::Pending { key_id: k } if k == key_id
    ));
    assert!(
        store
            .project_data_key("alpha", &g, &host)
            .unwrap()
            .confirmed()
            .is_none()
    );
    assert_eq!(
        store.pending_project_data_keys().unwrap(),
        vec![("alpha".to_string(), key_id)]
    );

    assert_eq!(
        store
            .confirm_project_data_keys(&[("alpha".into(), key_id)])
            .unwrap(),
        1
    );
    assert!(store.pending_project_data_keys().unwrap().is_empty());
    let (id, key) = store
        .project_data_key("alpha", &g, &host)
        .unwrap()
        .confirmed()
        .unwrap();
    assert_eq!(id, key_id);
    // The recovery wrapping holds the same key, without the host key.
    let rec = store
        .recover_project_data_key("alpha", &recovery)
        .unwrap()
        .unwrap();
    assert_eq!(rec.key_id, key_id);
    assert_eq!(rec.project_generation, g);
    assert!(same_key(&key, &rec.key));
    // Confirming again is a no-op.
    assert_eq!(
        store
            .confirm_project_data_keys(&[("alpha".into(), key_id)])
            .unwrap(),
        0
    );
}

#[test]
fn a_recreated_slug_never_gets_or_confirms_the_old_incarnations_key() {
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    let old_gen = project(&store, "alpha");
    let DataKeyState::Pending { key_id: old } = store
        .ensure_project_data_key("alpha", &old_gen, &host, &recovery.to_public())
        .unwrap()
    else {
        panic!()
    };
    // The project is deleted and the slug re-registered while a backup was in flight. Once
    // the project row is gone, even its own key is no longer handed out.
    assert!(store.delete_project("alpha").unwrap());
    assert!(store.project_data_key("alpha", &old_gen, &host).is_err());
    store.delete_project_data_key("alpha").unwrap();
    store.delete_project_data_key("alpha").unwrap(); // idempotent
    let new_gen = project(&store, "alpha");
    assert_ne!(old_gen, new_gen);

    // The in-flight backup still holds the old generation: it can neither mint nor get a key.
    assert!(
        store
            .ensure_project_data_key("alpha", &old_gen, &host, &recovery.to_public())
            .is_err()
    );
    let DataKeyState::Pending { key_id: new } = store
        .ensure_project_data_key("alpha", &new_gen, &host, &recovery.to_public())
        .unwrap()
    else {
        panic!()
    };
    assert_ne!(old, new);
    // That backup's confirmation names the old key: the new one must stay pending.
    assert_eq!(
        store
            .confirm_project_data_keys(&[("alpha".into(), old)])
            .unwrap(),
        0
    );
    store
        .confirm_project_data_keys(&[("alpha".into(), new)])
        .unwrap();
    // Even once the new key is confirmed, the old incarnation's data can't be sealed with it.
    assert!(store.project_data_key("alpha", &old_gen, &host).is_err());
    assert!(
        store
            .project_data_key("alpha", &new_gen, &host)
            .unwrap()
            .confirmed()
            .is_some()
    );
    // Unknown projects are skipped, not errors.
    assert_eq!(
        store
            .confirm_project_data_keys(&[("ghost".into(), DataKeyId::random())])
            .unwrap(),
        0
    );
}

#[test]
fn refuses_unregistered_projects_and_foreign_host_keys() {
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    assert!(
        store
            .ensure_project_data_key("nobody", "g", &host, &recovery.to_public())
            .is_err()
    );
    let g = project(&store, "alpha");
    store
        .ensure_project_data_key("alpha", &g, &host, &recovery.to_public())
        .unwrap();
    // A different host key file fails loudly while the key is still pending, before it could
    // ever be confirmed — never mints or uses another key.
    let stranger = HostKey::generate();
    assert!(store.project_data_key("alpha", &g, &stranger).is_err());
    assert!(
        store
            .ensure_project_data_key("alpha", &g, &stranger, &recovery.to_public())
            .is_err()
    );
    assert!(
        store
            .recover_project_data_key("alpha", &Identity::generate())
            .is_err()
    );
}

#[test]
fn a_row_copied_onto_another_project_does_not_unwrap() {
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    let ga = project(&store, "alpha");
    project(&store, "beta");
    let DataKeyState::Pending { key_id } = store
        .ensure_project_data_key("alpha", &ga, &host, &recovery.to_public())
        .unwrap()
    else {
        panic!()
    };
    store
        .confirm_project_data_keys(&[("alpha".into(), key_id)])
        .unwrap();
    // Simulate a bug (or a hostile write) putting alpha's row under beta. Even asked with the
    // generation the row claims, beta's name is in the wrapping's context.
    let txn = store.db.begin_write().unwrap();
    {
        let mut t = txn.open_table(PROJECT_DATA_KEYS).unwrap();
        let row = t.get("alpha").unwrap().unwrap().value().to_vec();
        t.insert("beta", row.as_slice()).unwrap();
    }
    txn.commit().unwrap();
    assert!(store.project_data_key("beta", &ga, &host).is_err());
    assert!(store.recover_project_data_key("beta", &recovery).is_err());
}

#[test]
fn a_key_row_from_another_incarnation_is_refused_not_reused() {
    // Teardown always deletes the row; if some future path skipped that, the leftover row
    // must fail loudly rather than be handed to (or block silently) the new incarnation.
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    let g = project(&store, "alpha");
    store
        .ensure_project_data_key("alpha", &g, &host, &recovery.to_public())
        .unwrap();
    let txn = store.db.begin_write().unwrap();
    {
        let mut t = txn.open_table(PROJECT_DATA_KEYS).unwrap();
        let mut row: StoredDataKey =
            serde_json::from_slice(t.get("alpha").unwrap().unwrap().value()).unwrap();
        row.project_generation = "an-older-incarnation".into();
        t.insert("alpha", serde_json::to_vec(&row).unwrap().as_slice())
            .unwrap();
    }
    txn.commit().unwrap();
    assert!(store.project_data_key("alpha", &g, &host).is_err());
    assert!(
        store
            .ensure_project_data_key("alpha", &g, &host, &recovery.to_public())
            .is_err()
    );
}

/// Every project with a key is listed, pending or confirmed; one without, or whose key was
/// deleted, is not.
#[test]
fn projects_with_data_keys_lists_pending_and_confirmed() {
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate().to_public());
    for id in ["a", "b", "c", "d"] {
        project(&store, id);
    }
    for id in ["a", "b", "d"] {
        let g = store.project_generation(id).unwrap().unwrap();
        store
            .ensure_project_data_key(id, &g, &host, &recovery)
            .unwrap();
    }
    let pending = store.pending_project_data_keys().unwrap();
    let a: Vec<_> = pending.into_iter().filter(|(p, _)| p == "a").collect();
    store.confirm_project_data_keys(&a).unwrap();
    store.delete_project_data_key("d").unwrap();
    let mut got = store.projects_with_data_keys().unwrap();
    got.sort();
    assert_eq!(got, vec!["a".to_string(), "b".to_string()]);
}
