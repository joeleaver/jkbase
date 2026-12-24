//! What the backup keeper's check VM says of a control-store copy, held against what the restore
//! really does with it.

use super::*;
use crate::store::copy_check::PARSED;
use jkbase_seal::{HostKey, Identity};
use redb::{MultimapTableDefinition, TableHandle};

type Judged = std::result::Result<(), CopyFault>;

fn project(id: &str) -> Project {
    Project {
        id: id.into(),
        name: id.into(),
        tenant_id: Some("t".into()),
        current_version: Some(3),
        state: ProjectState::Active,
        vm_ip: None,
        domains: Vec::new(),
        generation: None,
        offsite_backup: false,
    }
}

/// A stamped copy of a store with one project and its data key, and the recovery key.
fn copy(dir: &Path) -> (std::path::PathBuf, Identity) {
    let store = Store::open(&dir.join("live")).unwrap();
    let recovery = Identity::generate();
    store.create_project(&project("p")).unwrap();
    let g = store.project_generation("p").unwrap().unwrap();
    store
        .ensure_project_data_key("p", &g, &HostKey::generate(), &recovery.to_public())
        .unwrap();
    let at = dir.join("copy");
    store.snapshot_to(&at).unwrap();
    stamp_snapshot(&at, 1).unwrap();
    (at, recovery)
}

fn judge(at: &Path) -> Judged {
    judge_control_copy(Database::open(at).unwrap())
}

/// Every step of `restore-control` that reads the copy, on a copy of it.
fn restore(at: &Path, recovery: &Identity) -> Result<()> {
    let to = at.with_extension("restored");
    std::fs::copy(at, &to)?;
    inspect_snapshot(&to)?;
    registered_projects(&to)?;
    let store = Store::open(&to)?;
    store.list_projects()?;
    let dir = tempfile::tempdir_in(at.parent().unwrap())?;
    let key = dir.path().join("host.key");
    let host = HostKey::create_file(&key)?;
    store.move_to_new_host(recovery, || Ok(HostKey::load(&key)?))?;
    store.needs()?;
    drop(store);
    Store::open(&to)?.verify_host_wrappings(recovery, &host)?;
    Ok(())
}

fn put(at: &Path, def: TableDefinition<&str, &[u8]>, key: &str, row: Option<&[u8]>) {
    let db = Database::open(at).unwrap();
    let w = db.begin_write().unwrap();
    match row {
        Some(row) => drop(w.open_table(def).unwrap().insert(key, row).unwrap()),
        None => drop(w.open_table(def).unwrap().remove(key).unwrap()),
    }
    w.commit().unwrap();
}

/// A need that parses, but that no start and no restore can write to the file.
#[test]
fn a_need_no_start_can_read_is_no_good_copy() {
    let dir = tempfile::tempdir().unwrap();
    let (at, recovery) = copy(dir.path());
    let need = br#"{"name":"x","services":["server"],"added_unix":1}"#;
    put(&at, NEEDS, "x", Some(need));
    assert_eq!(judge(&at), Ok(()));
    put(&at, NEEDS, "y", Some(need));
    assert!(restore(&at, &recovery).is_err());
    assert!(judge(&at).is_err());
}

#[test]
fn a_snapshot_is_good_and_restores() {
    let dir = tempfile::tempdir().unwrap();
    let (at, recovery) = copy(dir.path());
    restore(&at, &recovery).unwrap();
    assert_eq!(judge(&at), Ok(()));
}

/// Whatever table the restore decodes, today's or one a later change adds: a row there that
/// stops a restore is never in a good copy. The restore itself says which those are.
#[test]
fn a_row_no_restore_can_read_is_never_in_a_good_copy() {
    // In memory where there is such a place: hundreds of restores, each syncing all it writes.
    let dir = tempfile::tempdir_in("/dev/shm").or_else(|_| tempfile::tempdir());
    let dir = dir.unwrap();
    let (at, recovery) = copy(dir.path());
    let one = dir.path().join("one");
    let owner = LedgerOwner::of(Some("t"), "p").key().unwrap();
    // The names rows go by: a project's, one of a project's things, an owner's and its project.
    let keys = [
        "k",
        "p",
        "p:k",
        "p/k",
        "p\0k",
        &format!("{owner}\0p"),
        &owner,
    ];
    let (mut stopped, mut said) = (Vec::new(), Vec::new());
    for def in BYTES_TABLES {
        for row in [&b"{\"half\":"[..], b"{}", b"\xff"] {
            // All at once first: most tables stop no restore, whatever the key.
            std::fs::copy(&at, &one).unwrap();
            for key in keys {
                put(&one, *def, key, Some(row));
            }
            if restore(&one, &recovery).is_ok() {
                continue;
            }
            stopped.push(def.name());
            for key in keys {
                std::fs::copy(&at, &one).unwrap();
                put(&one, *def, key, Some(row));
                if judge(&one).is_ok()
                    && let Err(e) = restore(&one, &recovery)
                {
                    said.push(format!("{} {key:?} {row:?}: {e:#}", def.name()));
                }
            }
        }
    }
    assert!(said.is_empty(), "good, but no restore: {said:#?}");
    // The test sees something: these are decoded by the move alone.
    for t in [
        PROJECTS,
        BUILDS,
        PORT_ALLOCATIONS,
        BACKUP_NAMED,
        BACKUP_ITEMS,
    ] {
        assert!(stopped.contains(&t.name()), "{}: {stopped:?}", t.name());
    }
}

#[test]
fn a_torn_row_is_bad_and_one_of_another_shape_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let (at, _) = copy(dir.path());
    for (def, _) in PARSED {
        put(&at, *def, "k", Some(b"{\"half\":"));
        match judge(&at).unwrap_err() {
            CopyFault::Bad(said) => assert!(said.contains(def.name()), "{said}"),
            r => panic!("{}: {r:?}", def.name()),
        }
        put(&at, *def, "k", Some(b"[\"what a newer server keeps\"]"));
        match judge(&at).unwrap_err() {
            CopyFault::Unknown(said) => assert!(said.contains(def.name()), "{said}"),
            r => panic!("{}: {r:?}", def.name()),
        }
        put(&at, *def, "k", None);
    }
    assert_eq!(judge(&at), Ok(()));
}

#[test]
fn a_state_this_version_does_not_know_is_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let (at, _) = copy(dir.path());
    let mut row = serde_json::to_value(project("q")).unwrap();
    row["state"] = "teleported".into();
    put(&at, PROJECTS, "q", Some(row.to_string().as_bytes()));
    assert!(matches!(judge(&at), Err(CopyFault::Unknown(_))));
}

#[test]
fn a_project_under_anothers_key_is_bad() {
    let dir = tempfile::tempdir().unwrap();
    let (at, recovery) = copy(dir.path());
    let row = serde_json::to_vec(&project("other")).unwrap();
    put(&at, PROJECTS, "q", Some(&row));
    restore(&at, &recovery).unwrap_err();
    match judge(&at) {
        Err(CopyFault::Bad(said)) => assert!(said.contains("is of \"other\""), "{said}"),
        r => panic!("{r:?}"),
    }
    // One no directory can be named after: the restore refuses it too.
    let row = serde_json::to_vec(&project("../q")).unwrap();
    put(&at, PROJECTS, "q", None);
    put(&at, PROJECTS, "../q", Some(&row));
    assert!(matches!(judge(&at), Err(CopyFault::Bad(_))));
}

#[test]
fn a_newer_servers_store_is_not_judged() {
    let dir = tempfile::tempdir().unwrap();
    let (at, _) = copy(dir.path());
    let two = dir.path().join("two");
    std::fs::copy(&at, &two).unwrap();
    let change = |at: &Path, f: fn(&redb::WriteTransaction)| {
        let db = Database::open(at).unwrap();
        let w = db.begin_write().unwrap();
        f(&w);
        w.commit().unwrap();
    };
    change(&at, |w| {
        let t = TableDefinition::<&str, &[u8]>::new("from_the_future");
        w.open_table(t).unwrap();
    });
    change(&two, |w| {
        let t = MultimapTableDefinition::<&str, &str>::new("many_from_the_future");
        w.open_multimap_table(t).unwrap();
    });
    for at in [at, two] {
        assert!(matches!(judge(&at), Err(CopyFault::Unknown(_))));
    }
}

#[test]
fn a_store_of_nobody_is_not_called_good() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("copy");
    let store = Store::open(&dir.path().join("live")).unwrap();
    store.snapshot_to(&at).unwrap();
    match judge(&at) {
        Err(CopyFault::Unknown(said)) => assert!(said.contains("no project"), "{said}"),
        r => panic!("{r:?}"),
    }
}

#[test]
fn some_other_database_is_not_a_control_store() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("empty");
    drop(Database::create(&at).unwrap());
    assert!(matches!(judge(&at), Err(CopyFault::Bad(_))));
}
