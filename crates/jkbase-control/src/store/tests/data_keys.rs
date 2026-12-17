use super::*;
use jkbase_seal::{DataKeyId, HostKey, Identity, ObjectId};

fn project(store: &Store, id: &str) {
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
        })
        .unwrap();
}

fn same_key(a: &jkbase_seal::DataKey, b: &jkbase_seal::DataKey) -> bool {
    let id = ObjectId::from_bytes([5; 16]);
    a.object_key(&id) == b.object_key(&id)
}

#[test]
fn a_new_key_is_pending_until_confirmed_then_unwraps() {
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    project(&store, "alpha");
    assert!(matches!(
        store.project_data_key("alpha", &host).unwrap(),
        DataKeyState::Missing
    ));

    let DataKeyState::Pending { key_id } = store
        .ensure_project_data_key("alpha", &host, &recovery.to_public())
        .unwrap()
    else {
        panic!("a fresh key must start pending");
    };
    // Idempotent: the same key, still pending, and never handed out.
    assert!(matches!(
        store.ensure_project_data_key("alpha", &host, &recovery.to_public()).unwrap(),
        DataKeyState::Pending { key_id: k } if k == key_id
    ));
    assert!(
        store
            .project_data_key("alpha", &host)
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
        .project_data_key("alpha", &host)
        .unwrap()
        .confirmed()
        .unwrap();
    assert_eq!(id, key_id);
    // The recovery wrapping holds the same key, without the host key.
    let (rid, rkey) = store
        .recover_project_data_key("alpha", &recovery)
        .unwrap()
        .unwrap();
    assert_eq!(rid, key_id);
    assert!(same_key(&key, &rkey));
    // Confirming again is a no-op.
    assert_eq!(
        store
            .confirm_project_data_keys(&[("alpha".into(), key_id)])
            .unwrap(),
        0
    );
}

#[test]
fn confirmation_names_one_generation_and_survives_no_recreate() {
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    project(&store, "alpha");
    let DataKeyState::Pending { key_id: old } = store
        .ensure_project_data_key("alpha", &host, &recovery.to_public())
        .unwrap()
    else {
        panic!()
    };
    // The project is deleted and the slug recreated while a backup was in flight.
    store.delete_project_data_key("alpha").unwrap();
    store.delete_project_data_key("alpha").unwrap(); // idempotent
    let DataKeyState::Pending { key_id: new } = store
        .ensure_project_data_key("alpha", &host, &recovery.to_public())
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
    assert!(
        store
            .project_data_key("alpha", &host)
            .unwrap()
            .confirmed()
            .is_none()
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
            .ensure_project_data_key("nobody", &host, &recovery.to_public())
            .is_err()
    );
    project(&store, "alpha");
    let DataKeyState::Pending { key_id } = store
        .ensure_project_data_key("alpha", &host, &recovery.to_public())
        .unwrap()
    else {
        panic!()
    };
    store
        .confirm_project_data_keys(&[("alpha".into(), key_id)])
        .unwrap();
    // A different host key file must fail loudly, never mint or use another key.
    assert!(
        store
            .project_data_key("alpha", &HostKey::generate())
            .is_err()
    );
    assert!(
        store
            .ensure_project_data_key("alpha", &HostKey::generate(), &recovery.to_public())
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
    project(&store, "alpha");
    project(&store, "beta");
    let DataKeyState::Pending { key_id } = store
        .ensure_project_data_key("alpha", &host, &recovery.to_public())
        .unwrap()
    else {
        panic!()
    };
    store
        .confirm_project_data_keys(&[("alpha".into(), key_id)])
        .unwrap();
    // Simulate a bug (or a hostile write) putting alpha's row under beta.
    let txn = store.db.begin_write().unwrap();
    {
        let mut t = txn.open_table(PROJECT_DATA_KEYS).unwrap();
        let row = t.get("alpha").unwrap().unwrap().value().to_vec();
        t.insert("beta", row.as_slice()).unwrap();
    }
    txn.commit().unwrap();
    assert!(store.project_data_key("beta", &host).is_err());
    assert!(store.recover_project_data_key("beta", &recovery).is_err());
}
