use super::*;

fn project(store: &Store, id: &str, tenant: &str) {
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
}

/// A store with project `p`, of tenant `t`, and a database.
fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("c.redb")).unwrap();
    project(&s, "p", "t");
    s.set_deployed_tier("p", "colocated").unwrap();
    (s, dir)
}

fn begin(s: &Store, backup: &str) -> DbRestore {
    match s.begin_db_restore("p", "t", backup).unwrap() {
        RestoreStart::Started(row) => row,
        other => panic!("{other:?}"),
    }
}

fn last(s: &Store) -> DbRestore {
    s.last_db_restore("p").unwrap().unwrap()
}

#[test]
fn a_restore_is_on_record_from_its_start_to_its_end() {
    let (s, _d) = store();
    assert_eq!(s.last_db_restore("p").unwrap(), None);

    let a = begin(&s, "b1");
    assert_eq!(last(&s), a);
    assert_eq!((a.status, a.ended_at_ms), (RestoreStatus::Running, None));
    assert!(
        s.end_db_restore("p", &a.restore_id, Err("disk full"))
            .unwrap()
    );
    let ended = last(&s);
    assert_eq!(ended.status, RestoreStatus::Failed);
    assert_eq!(ended.reason.as_deref(), Some("disk full"));
    assert!(ended.ended_at_ms.unwrap() >= ended.started_at_ms);

    let b = begin(&s, "b2");
    assert_ne!(b.restore_id, a.restore_id);
    assert_eq!(last(&s).reason, None, "nothing of the one before");
    assert!(s.end_db_restore("p", &b.restore_id, Ok(())).unwrap());
    assert_eq!(last(&s).status, RestoreStatus::Done);
    assert!(
        !s.end_db_restore("p", &b.restore_id, Err("late")).unwrap(),
        "one that ended stays as it ended"
    );
    assert_eq!(last(&s).status, RestoreStatus::Done);
}

#[test]
fn of_restores_begun_at_once_one_runs() {
    let (s, _d) = store();
    let started = std::thread::scope(|scope| {
        let all: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| s.begin_db_restore("p", "t", "b").unwrap()))
            .collect();
        all.into_iter()
            .map(|t| t.join().unwrap())
            .filter(|r| matches!(r, RestoreStart::Started(_)))
            .count()
    });
    assert_eq!(started, 1);
    // Another project's is its own.
    project(&s, "p2", "t");
    assert!(matches!(
        s.begin_db_restore("p2", "t", "b").unwrap(),
        RestoreStart::Started(_)
    ));
}

#[test]
fn a_restore_outlives_neither_its_project_nor_its_owner() {
    for tombstone in [true, false] {
        let (s, _d) = store();
        let old = begin(&s, "b");
        assert_eq!(
            s.begin_db_restore("p", "someone-else", "b").unwrap(),
            RestoreStart::NoProject
        );
        if tombstone {
            s.tombstone_project("p").unwrap().unwrap();
            assert_eq!(
                s.begin_db_restore("p", "t", "b").unwrap(),
                RestoreStart::NoProject
            );
            s.clear_project_tombstone("p").unwrap();
        } else {
            assert!(s.delete_project("p").unwrap());
        }
        project(&s, "p", "new-owner");
        assert_eq!(s.last_db_restore("p").unwrap(), None);
        // The old one ends late: before the new owner's first, and during it.
        assert!(!s.end_db_restore("p", &old.restore_id, Ok(())).unwrap());
        assert_eq!(s.last_db_restore("p").unwrap(), None);
        let RestoreStart::Started(new) = s.begin_db_restore("p", "new-owner", "c").unwrap() else {
            panic!("the deleted project's restore holds nothing up");
        };
        assert!(!s.end_db_restore("p", &old.restore_id, Ok(())).unwrap());
        assert_eq!(last(&s), new);
    }
}

#[test]
fn a_restore_cut_off_by_a_database_drop_still_ends() {
    let (s, _d) = store();
    let a = begin(&s, "b");
    s.record_db_dropped("p").unwrap();
    assert!(s.end_db_restore("p", &a.restore_id, Err("gone")).unwrap());
    assert_eq!(last(&s).status, RestoreStatus::Failed);
}

#[test]
fn what_was_running_at_boot_failed() {
    let (s, _d) = store();
    assert!(s.fail_running_db_restores("restarted").unwrap().is_empty());
    let done = begin(&s, "b");
    s.end_db_restore("p", &done.restore_id, Ok(())).unwrap();
    project(&s, "q", "t");
    s.begin_db_restore("q", "t", "b").unwrap();

    let cut_off = s.fail_running_db_restores("restarted").unwrap();
    assert_eq!(last(&s).status, RestoreStatus::Done);
    let q = s.last_db_restore("q").unwrap().unwrap();
    assert_eq!(cut_off, [("q".to_string(), q.clone())]);
    assert_eq!(q.status, RestoreStatus::Failed);
    assert_eq!(q.reason.as_deref(), Some("restarted"));
    assert!(q.ended_at_ms.is_some());
}

/// The engine skips it, and only then: never said of what isn't known to be the same.
#[test]
fn the_same_backup_again_is_told_apart() {
    let (s, _d) = store();
    let run = |backup: &str, outcome| {
        let r = begin(&s, backup);
        s.end_db_restore("p", &r.restore_id, outcome).unwrap();
        r.same_as_last
    };
    assert!(!run("b1", Ok(())), "the first");
    assert!(run("b1", Ok(())));
    assert!(run("b1", Err("x")));
    assert!(
        !run("b1", Ok(())),
        "after a failure anything may be in there"
    );
    assert!(!run("b2", Ok(())), "another backup");
    s.record_db_dropped("p").unwrap();
    assert!(!run("b2", Ok(())), "no database on record");
    assert!(!run("b2", Ok(())), "none on record, twice");
    s.set_deployed_tier("p", "colocated").unwrap();
    assert!(!run("b2", Ok(())), "a new database");
    assert!(run("b2", Ok(())));
}
