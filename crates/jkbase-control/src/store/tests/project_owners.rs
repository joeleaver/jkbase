use super::*;

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

fn index(s: &Store) -> Vec<String> {
    let txn = s.db.begin_read().unwrap();
    let table = txn.open_table(PROJECTS_BY_OWNER).unwrap();
    table
        .iter()
        .unwrap()
        .map(|e| e.unwrap().0.value().to_string())
        .collect()
}

fn limit(s: &Store, tenant: &str) -> u64 {
    s.backup_usage(LedgerOwner::Tenant(tenant), 0)
        .unwrap()
        .limit
        .bytes
}

#[test]
fn the_index_follows_create_and_both_deletes() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    project(&s, "beta", "t");
    project(&s, "gamma", "u");
    assert_eq!(index(&s), ["t:t\0alpha", "t:t\0beta", "t:u\0gamma"]);
    let one = 2 * DEFAULT_QUOTA.storage_bytes_max;
    assert_eq!((limit(&s, "t"), limit(&s, "u")), (2 * one, one));

    s.tombstone_project("alpha").unwrap().unwrap();
    assert!(s.delete_project("gamma").unwrap());
    assert_eq!(index(&s), ["t:t\0beta"]);
    assert_eq!((limit(&s, "t"), limit(&s, "u")), (one, 0));
}

#[test]
fn update_project_refuses_to_change_the_owner() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = s.project_generation("alpha").unwrap().unwrap();
    s.set_backup_named("alpha", &g, 7, 1).unwrap();
    let mut moved = s.get_project("alpha").unwrap().unwrap();
    for to in [Some("u".to_string()), None] {
        moved.tenant_id = to;
        let err = s.update_project(&moved).unwrap_err();
        assert!(!is_project_write_conflict(&err), "{err}");
    }
    let row = s.get_project("alpha").unwrap().unwrap();
    assert_eq!(row.tenant_id.as_deref(), Some("t"));
    assert_eq!(index(&s), ["t:t\0alpha"]);
    let usage = s.backup_usage(LedgerOwner::Tenant("t"), 0).unwrap();
    assert_eq!(usage.named, Usage { bytes: 7, files: 1 });
    // Any other field still writes.
    let mut p = row;
    p.current_version = Some(2);
    s.update_project(&p).unwrap();
}

#[test]
fn open_reconciles_a_missing_or_stale_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.redb");
    {
        let s = Store::open(&path).unwrap();
        project(&s, "alpha", "t");
        project(&s, "beta", "t");
        // As an older binary leaves it: one row unindexed, one entry for a gone project, one
        // naming the wrong owner.
        let txn = s.db.begin_write().unwrap();
        {
            let mut t = txn.open_table(PROJECTS_BY_OWNER).unwrap();
            t.remove("t:t\0beta").unwrap();
            t.insert("t:t\0gone", [].as_slice()).unwrap();
            t.insert("t:u\0alpha", [].as_slice()).unwrap();
        }
        txn.commit().unwrap();
        // Readers never lend room from a stale entry.
        assert_eq!(limit(&s, "u"), 0);
        assert_eq!(limit(&s, "t"), 2 * DEFAULT_QUOTA.storage_bytes_max);
    }
    for _ in 0..2 {
        let s = Store::open(&path).unwrap();
        assert_eq!(index(&s), ["t:t\0alpha", "t:t\0beta"]);
        assert_eq!(limit(&s, "t"), 4 * DEFAULT_QUOTA.storage_bytes_max);
    }
}

/// A project whose row can't be read still lends its owner its quota, also after the next open: else what
/// the owner's other projects back up might be over the limit.
#[test]
fn a_row_that_cant_be_read_still_lends_its_quota() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.redb");
    for n in 0..3 {
        let s = Store::open(&path).unwrap();
        if n == 0 {
            project(&s, "alpha", "t");
            project(&s, "beta", "t");
            let quota = QuotaLimits {
                storage_bytes_max: 100,
                ..DEFAULT_QUOTA
            };
            s.set_quota("beta", &quota).unwrap();
            test_support::plant_project_row(&s, "beta", b"{");
        }
        assert_eq!(index(&s), ["t:t\0alpha", "t:t\0beta"]);
        let alphas = 2 * DEFAULT_QUOTA.storage_bytes_max;
        assert_eq!(limit(&s, "t"), alphas + 200, "open {n}");
        assert_eq!(limit(&s, "u"), 0);
    }
}
