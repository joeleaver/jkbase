use super::*;
use jkbase_seal::{HostKey, Identity};
use redb::TableHandle;

fn row(store: &Store, id: &str) -> StoredDataKey {
    let txn = store.db.begin_read().unwrap();
    let t = txn.open_table(PROJECT_DATA_KEYS).unwrap();
    serde_json::from_slice(t.get(id).unwrap().unwrap().value()).unwrap()
}

fn put_row(store: &Store, id: &str, row: &StoredDataKey) {
    let txn = store.db.begin_write().unwrap();
    txn.open_table(PROJECT_DATA_KEYS)
        .unwrap()
        .insert(id, serde_json::to_vec(row).unwrap().as_slice())
        .unwrap();
    txn.commit().unwrap();
}

fn put_raw(store: &Store, def: TableDefinition<&str, &[u8]>, key: &str, value: &[u8]) {
    let txn = store.db.begin_write().unwrap();
    txn.open_table(def).unwrap().insert(key, value).unwrap();
    txn.commit().unwrap();
}

fn rows_in(store: &Store, def: TableDefinition<&str, &[u8]>) -> usize {
    let txn = store.db.begin_read().unwrap();
    let t = txn.open_table(def).unwrap();
    t.iter().unwrap().count()
}

/// Register `id` with a data key under `host`.
fn keyed(store: &Store, id: &str, host: &HostKey, recovery: &Identity) -> String {
    project(store, id, "t");
    let g = store.project_generation(id).unwrap().unwrap();
    store
        .ensure_project_data_key(id, &g, host, &recovery.to_public())
        .unwrap();
    g
}

/// A host key and what a restore is given to get it.
fn host_file(dir: &Path) -> (HostKey, impl Fn() -> Result<HostKey> + use<>) {
    let path = dir.join("host.key");
    let key = HostKey::create_file(&path).unwrap();
    (key, move || Ok(HostKey::load(&path)?))
}

#[test]
fn every_key_moves_to_the_new_host_key_and_keeps_its_state() {
    let (store, _p) = tmp_db();
    let dir = tempfile::tempdir().unwrap();
    let (old, recovery) = (HostKey::generate(), Identity::generate());
    let (new, load) = host_file(dir.path());
    let ids: Vec<String> = (0..40).map(|i| format!("p{i}")).collect();
    for id in &ids[..39] {
        keyed(&store, id, &old, &recovery);
    }
    let sent = store.pending_project_data_keys().unwrap();
    store.confirm_project_data_keys(&sent).unwrap();
    let g = keyed(&store, &ids[39], &old, &recovery);
    let before: Vec<_> = ids.iter().map(|id| row(&store, id)).collect();
    assert!(store.verify_host_wrappings(&recovery, &new).is_err());

    let moved = store.move_to_new_host(&recovery, load).unwrap();
    assert_eq!(moved.data_keys, 40);
    assert_eq!(store.verify_host_wrappings(&recovery, &new).unwrap(), 40);
    assert!(store.verify_host_wrappings(&recovery, &old).is_err());
    for (id, was) in ids.iter().zip(before) {
        let now = row(&store, id);
        assert_ne!(now.host_wrapped, was.host_wrapped);
        let host_wrapped = was.host_wrapped.clone();
        let same = StoredDataKey {
            host_wrapped,
            ..now
        };
        assert_eq!(
            serde_json::to_string(&same).unwrap(),
            serde_json::to_string(&was).unwrap()
        );
    }
    // Still not to be used before a copy holds it.
    assert_eq!(store.pending_project_data_keys().unwrap().len(), 1);
    assert!(matches!(
        store.project_data_key("p39", &g, &new).unwrap(),
        DataKeyState::Pending { .. }
    ));
}

#[test]
fn one_key_that_does_not_open_stops_everything_before_a_host_key_is_made() {
    let (store, _p) = tmp_db();
    let (old, recovery) = (HostKey::generate(), Identity::generate());
    for id in ["a", "b", "c"] {
        keyed(&store, id, &old, &recovery);
    }
    // Another project's wrapping: whole, but bound to that one.
    let good = row(&store, "b");
    let swapped = StoredDataKey {
        recovery_wrapped: row(&store, "a").recovery_wrapped,
        ..good.clone()
    };
    put_row(&store, "b", &swapped);
    put_raw(&store, HOSTS, "h", b"{}");
    let refused = |recovery: &Identity| {
        let e = store
            .move_to_new_host(recovery, || panic!("asked for a host key"))
            .unwrap_err();
        assert_eq!(rows_in(&store, HOSTS), 1, "nothing was written");
        format!("{e:#}")
    };
    let e = refused(&recovery);
    assert!(e.contains("1 of 3 data keys"), "{e}");
    assert!(e.contains("data key for b"), "{e}");
    let e = refused(&Identity::generate());
    assert!(e.contains("3 of 3 data keys"), "{e}");

    // The host key failing writes nothing either.
    put_row(&store, "b", &good);
    let e = store
        .move_to_new_host(&recovery, || anyhow::bail!("no such directory"))
        .unwrap_err();
    assert!(e.to_string().contains("no such directory"));
    assert_eq!(rows_in(&store, HOSTS), 1);
    assert_eq!(store.verify_host_wrappings(&recovery, &old).unwrap(), 3);
}

#[test]
fn a_host_wrapping_of_another_key_is_found() {
    let (store, _p) = tmp_db();
    let (host, recovery) = (HostKey::generate(), Identity::generate());
    let g = keyed(&store, "a", &host, &recovery);
    let first = row(&store, "a");
    assert_eq!(store.verify_host_wrappings(&recovery, &host).unwrap(), 1);
    // Another data key, wrapped by the right host key for the very same row.
    let id = jkbase_seal::DataKeyId::from_hex(&first.key_id).unwrap();
    let ctx = jkbase_seal::wrap::KeyContext {
        project_id: "a",
        project_generation: &g,
        key_id: &id,
    };
    let other = jkbase_seal::wrap::for_host(&host, &jkbase_seal::DataKey::generate(), ctx);
    let host_wrapped = base64::engine::general_purpose::STANDARD.encode(other);
    put_row(
        &store,
        "a",
        &StoredDataKey {
            host_wrapped,
            ..first
        },
    );
    let e = store.verify_host_wrappings(&recovery, &host).unwrap_err();
    assert!(e.to_string().contains("another key"), "{e}");
}

fn now() -> u64 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    t.unwrap().as_secs()
}

fn build(id: u64, phase: BuildPhase) -> BuildRecord {
    serde_json::from_value(serde_json::json!({
        "project_id": "ran", "build_id": id, "phase": phase,
        "targets": [{"name": "web", "kind": "server", "phase": phase}],
        "created_at": 1, "updated_at": 1,
    }))
    .unwrap()
}

#[test]
fn what_was_true_only_of_the_lost_machine_goes_and_the_rest_stays() {
    let (store, _p) = tmp_db();
    let recovery = Identity::generate();
    for id in ["ran", "slept", "stopped", "never"] {
        project(&store, id, "t");
    }
    for (id, state, version) in [
        ("ran", ProjectState::Active, Some(4)),
        ("slept", ProjectState::Hibernated, Some(2)),
        ("stopped", ProjectState::Stopped, Some(1)),
        ("never", ProjectState::Active, None),
    ] {
        let mut p = store.get_project(id).unwrap().unwrap();
        (p.state, p.current_version) = (state, version);
        p.vm_ip = Some("172.16.0.9".into());
        store.update_project(&p).unwrap();
    }
    store.save_deployment(&meta("ran", 7)).unwrap();
    for def in OF_THE_OLD_HOST {
        // Deployments are read, for their numbers.
        if def.name() != DEPLOYMENTS.name() {
            put_raw(&store, *def, "x", b"{}");
        }
    }
    store.save_build(&build(1, BuildPhase::Succeeded)).unwrap();
    store.save_build(&build(2, BuildPhase::Building)).unwrap();
    store.set_secret("ran", "KEY", "value").unwrap();
    store.set_deployed_tier("ran", "dedicated").unwrap();
    let db = store.db_incarnation("ran").unwrap().unwrap();
    let item = store
        .db_backup_item("ran", &db.project_generation, &db.incarnation)
        .unwrap();
    let port = PortAllocation {
        project_id: "ran".into(),
        name: "voice".into(),
        proto: "udp".into(),
        external_port: 20_007,
        guest_port: 9987,
        agent_udp_port: 1,
        pinned: false,
        host_id: "lost-host".into(),
        placement_epoch: 0,
    };
    store.save_port_allocation(&port).unwrap();
    store.record_index_backup_confirmed("ran", 7).unwrap();
    store.record_control_store_sent(99).unwrap();
    let owner = LedgerOwner::Tenant("t");
    let held = Usage {
        bytes: 1000,
        files: 3,
    };
    let g = store.project_generation("ran").unwrap().unwrap();
    store
        .set_backup_named("ran", &g, held.bytes, held.files)
        .unwrap();
    let before = store.backup_usage(owner, now()).unwrap();

    let host = || Ok(HostKey::generate());
    let moved = store.move_to_new_host(&recovery, host).unwrap();
    assert_eq!(moved.to_redeploy, ["ran", "slept"]);
    for def in OF_THE_OLD_HOST {
        assert_eq!(rows_in(&store, *def), 0, "{}", def.name());
    }
    let state = |id: &str| store.get_project(id).unwrap().unwrap().state;
    assert_eq!(state("ran"), ProjectState::NeedsRedeploy);
    assert_eq!(state("slept"), ProjectState::NeedsRedeploy);
    assert_eq!(state("stopped"), ProjectState::Stopped);
    assert_eq!(state("never"), ProjectState::Active);
    assert!(
        store
            .list_projects()
            .unwrap()
            .iter()
            .all(|p| p.vm_ip.is_none())
    );
    assert_eq!(store.project_generation("ran").unwrap().unwrap(), g);
    // No version number is used twice.
    assert_eq!(store.allocate_deploy_version("ran", 0).unwrap(), 8);
    assert_eq!(store.allocate_deploy_version("slept", 0).unwrap(), 3);

    let builds = store.list_builds("ran").unwrap();
    let phases: Vec<_> = builds.iter().map(|b| (b.build_id, b.phase)).collect();
    assert_eq!(
        phases,
        [(2, BuildPhase::Failed), (1, BuildPhase::Succeeded)]
    );
    assert_eq!(builds[0].targets[0].phase, BuildPhase::Failed);
    assert!(builds[0].error.is_some() && builds[1].error.is_none());

    assert_eq!(store.list_secrets("ran").unwrap().len(), 1);
    let kept = store.get_port_allocation("ran", "voice").unwrap().unwrap();
    assert_eq!((kept.external_port, kept.host_id.as_str()), (20_007, ""));
    assert_eq!(store.confirmed_index_seq("ran").unwrap(), Some(7));
    assert_eq!(store.control_store_sent_unix().unwrap(), None);

    // The next database is another one, and the old one's copies aren't retired.
    let next = store.db_incarnation("ran").unwrap().unwrap();
    assert_ne!(next.incarnation, db.incarnation);
    assert!(
        store
            .db_backup_item("ran", &db.project_generation, &db.incarnation)
            .is_err()
    );
    let old = store.get_backup_item(&item).unwrap().unwrap();
    assert_eq!(old.retired_unix, None);
    assert_eq!(
        store.get_deployed_tier("ran").unwrap().unwrap(),
        "dedicated"
    );

    // Locked off-host all the same, now without a name.
    let after = store.backup_usage(owner, now()).unwrap();
    assert_eq!(before.named, held);
    assert_eq!(after.named, Usage::default());
    assert_eq!(after.used(), before.used());

    // Once more changes nothing.
    let again = store.move_to_new_host(&recovery, host).unwrap();
    assert_eq!(again.to_redeploy, moved.to_redeploy);
    let twice = store.backup_usage(owner, now()).unwrap();
    assert_eq!(twice.used(), before.used());
}

#[test]
fn a_store_without_projects_moves() {
    let (store, _p) = tmp_db();
    let moved = store
        .move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap();
    assert_eq!(moved, MovedToNewHost::default());
}

#[test]
fn a_stamped_snapshot_says_when_it_was_taken_and_what_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("src.redb")).unwrap();
    keyed(&store, "a", &HostKey::generate(), &Identity::generate());
    project(&store, "b", "t");
    let snap = dir.path().join("snap.redb");
    store.snapshot_to(&snap).unwrap();
    let facts = inspect_snapshot(&snap).unwrap();
    assert_eq!((facts.taken_unix, facts.projects), (None, 2));
    assert_eq!((facts.tenants, facts.data_keys), (0, 1));
    stamp_snapshot(&snap, 1234).unwrap();
    assert_eq!(inspect_snapshot(&snap).unwrap().taken_unix, Some(1234));

    // The stamp is the copy's alone: a store that went live from one doesn't hand it on.
    let live = Store::open(&snap).unwrap();
    live.move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap_err();
    live.delete_project_data_key("a").unwrap();
    live.move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap();
    drop(live);
    assert_eq!(inspect_snapshot(&snap).unwrap().taken_unix, None);
}

#[test]
fn a_file_that_is_no_control_store_is_refused_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = |n: &str| dir.path().join(n);
    let refused = |p: &Path| format!("{:#}", inspect_snapshot(p).unwrap_err());

    std::fs::write(path("text"), b"not a database at all").unwrap();
    assert!(refused(&path("text")).contains("not a control store"));

    // Some other redb file, as an object store's index is.
    let db = Database::create(path("other")).unwrap();
    let txn = db.begin_write().unwrap();
    txn.open_table(PROJECTS).unwrap();
    txn.commit().unwrap();
    drop(db);
    assert!(refused(&path("other")).contains("it has no table"));

    // One from a later version: opening it here would drop what we don't know.
    let store = Store::open(&path("newer")).unwrap();
    let txn = store.db.begin_write().unwrap();
    let new: TableDefinition<&str, &[u8]> = TableDefinition::new("from_the_future");
    txn.open_table(new).unwrap();
    txn.commit().unwrap();
    drop(store);
    assert!(refused(&path("newer")).contains("from_the_future"));
}
