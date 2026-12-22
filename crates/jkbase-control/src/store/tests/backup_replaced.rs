use super::*;

const NOW: u64 = 1_700_000_000;

fn u(bytes: u64, files: u64) -> Usage {
    Usage { bytes, files }
}

#[test]
fn a_replaced_store_is_settled_once_and_outlives_its_project() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("c.redb")).unwrap();
    project(&s, "p", "t");
    let owner = LedgerOwner::Tenant("t");
    let generation = s.project_generation("p").unwrap().unwrap();
    assert_eq!(s.backup_held(owner, "p").unwrap(), u(0, 0));
    s.set_backup_named("p", &generation, 100, 3).unwrap();
    assert_eq!(
        s.reserve_backup(owner, 10, 1, NOW).unwrap(),
        Reserve::Granted
    );
    assert_eq!(s.backup_held(owner, "p").unwrap(), u(110, 4));
    assert_eq!(s.backup_held(owner, "q").unwrap(), u(10, 1));

    let settle = |restore: &str, n| {
        s.settle_replaced(owner, "p", &generation, restore, n, NOW)
            .unwrap()
    };
    let tail = |at| s.backup_usage(owner, at).unwrap().tail;
    // Counted by file id: a later bound for the same restore adds nothing.
    assert!(settle("one", u(0, 0)));
    assert!(!settle("one", u(50, 2)));
    assert_eq!(tail(NOW), u(0, 0));
    s.tombstone_project("p").unwrap().unwrap();
    s.clear_project_tombstone("p").unwrap();
    let retired = tail(NOW);
    assert!(settle("two", u(50, 2)));
    assert!(!settle("two", u(50, 2)));
    assert_eq!(tail(NOW), retired.plus(u(50, 2)));
    // For at least as long as the lock.
    let lock = BACKUP_LOCK_DAYS * 86_400;
    assert!(tail(NOW + lock - 1) == retired.plus(u(50, 2)));
    assert_eq!(tail(NOW + lock + 86_400), retired);
}
