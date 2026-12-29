use super::*;
use crate::store::snapshot::{Known, UNKNOWN_TABLES};
use jkbase_seal::{HostKey, Identity};
use redb::{ReadableTable, TableHandle};
use std::collections::BTreeSet;

type Rows = Vec<(String, Vec<u8>)>;

fn bytes_rows(db: &Database, def: TableDefinition<&str, &[u8]>) -> Rows {
    let txn = db.begin_read().unwrap();
    let t = txn.open_table(def).unwrap();
    t.iter()
        .unwrap()
        .map(|e| {
            let (k, v) = e.unwrap();
            (k.value().to_string(), v.value().to_vec())
        })
        .collect()
}

fn u64_rows(db: &Database, def: TableDefinition<&str, u64>) -> Vec<(String, u64)> {
    let txn = db.begin_read().unwrap();
    let t = txn.open_table(def).unwrap();
    t.iter()
        .unwrap()
        .map(|e| {
            let (k, v) = e.unwrap();
            (k.value().to_string(), v.value())
        })
        .collect()
}

fn table_names(db: &Database) -> (BTreeSet<String>, BTreeSet<String>) {
    use redb::MultimapTableHandle;
    let txn = db.begin_read().unwrap();
    let plain = txn
        .list_tables()
        .unwrap()
        .map(|t| t.name().to_string())
        .collect();
    let multi = txn
        .list_multimap_tables()
        .unwrap()
        .map(|t| t.name().to_string())
        .collect();
    (plain, multi)
}

/// A store with rows in tables of both value types, the backup catalogue included.
fn populated(dir: &std::path::Path) -> Store {
    let store = Store::open(&dir.join("src.redb")).unwrap();
    project(&store, "alpha", "t1");
    project(&store, "beta", "t2");
    store.set_secret("alpha", "KEY", "value").unwrap();
    store.set_deployed_tier("alpha", "colocated").unwrap();
    let db = store.db_incarnation("alpha").unwrap().unwrap();
    let item = store
        .db_backup_item("alpha", &db.project_generation, &db.incarnation)
        .unwrap();
    store
        .record_backup_copy(
            &item,
            SentObject {
                name: "r/1".into(),
                version_id: "v1".into(),
            },
            10,
        )
        .unwrap();
    store.record_index_backup_confirmed("alpha", 7).unwrap();
    store.record_control_store_sent(99, "v1").unwrap();
    store
}

#[test]
fn a_snapshot_holds_every_row_of_every_table() {
    let dir = tempfile::tempdir().unwrap();
    let store = populated(dir.path());
    let dst = dir.path().join("snap.redb");
    store.snapshot_to(&dst).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Raw: every table, row for row.
    let copy = Database::open(&dst).unwrap();
    for def in BYTES_TABLES {
        assert_eq!(
            bytes_rows(store.db.raw(), *def),
            bytes_rows(&copy, *def),
            "{}",
            def.name()
        );
    }
    for def in U64_TABLES {
        assert_eq!(
            u64_rows(store.db.raw(), *def),
            u64_rows(&copy, *def),
            "{}",
            def.name()
        );
    }
    assert!(!bytes_rows(&copy, PROJECTS).is_empty());
    drop(copy);

    // And through the store's own API.
    let restored = Store::open(&dst).unwrap();
    let ids = |s: &Store| {
        let mut v: Vec<_> = s
            .list_projects()
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect();
        v.sort();
        v
    };
    assert_eq!(ids(&restored), ["alpha", "beta"]);
    assert_eq!(restored.list_secrets("alpha").unwrap().len(), 1);
    assert_eq!(restored.confirmed_index_seq("alpha").unwrap(), Some(7));
    assert_eq!(restored.control_store_sent_unix().unwrap(), Some(99));
    let items = restored.list_backup_items("alpha").unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(restored.list_backup_copies(&items[0].0).unwrap().len(), 1);
}

/// The guard against a table added later without updating `tables.rs`: whatever the source
/// holds, the copy holds, and nothing is a multimap table `snapshot_to` can't copy.
#[test]
fn the_copy_has_exactly_the_source_tables() {
    let dir = tempfile::tempdir().unwrap();
    let store = populated(dir.path());
    let dst = dir.path().join("snap.redb");
    store.snapshot_to(&dst).unwrap();
    let (src_plain, src_multi) = table_names(store.db.raw());
    let (dst_plain, dst_multi) = table_names(&Database::open(&dst).unwrap());
    assert_eq!(src_plain, dst_plain);
    assert_eq!(src_multi, dst_multi);
    assert!(src_multi.is_empty());
    assert_eq!(src_plain.len(), BYTES_TABLES.len() + U64_TABLES.len());
}

/// Every table name the crate's source defines (`TableDefinition::new("…")`, tests aside), and
/// whether any multimap table is defined at all.
fn defined_tables() -> (BTreeSet<String>, bool) {
    fn walk(dir: &std::path::Path, names: &mut BTreeSet<String>, multi: &mut bool) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n != "tests") {
                    walk(&path, names, multi);
                }
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            *multi |= src.contains("MultimapTableDefinition");
            for (i, _) in src.match_indices("TableDefinition::new(") {
                let rest = &src[i + "TableDefinition::new(".len()..];
                let rest = rest.trim_start().strip_prefix('"').unwrap_or_else(|| {
                    panic!("{}: a table name that is not a literal", path.display())
                });
                names.insert(rest[..rest.find('"').unwrap()].to_string());
            }
        }
    }
    let (mut names, mut multi) = (BTreeSet::new(), false);
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    walk(&src, &mut names, &mut multi);
    (names, multi)
}

/// The other half of the guard: a table defined but missing from `tables.rs`'s lists is never
/// created by `Store::open`, so the store-vs-copy comparison above can't see it until something
/// writes to it. This compares the source's definitions with the lists directly.
#[test]
fn every_defined_table_is_in_a_snapshot_list() {
    let (defined, multi) = defined_tables();
    assert!(
        !multi,
        "a multimap table needs its own typed list and copy in snapshot.rs"
    );
    let listed: BTreeSet<String> = BYTES_TABLES
        .iter()
        .map(|d| d.name().to_string())
        .chain(U64_TABLES.iter().map(|d| d.name().to_string()))
        .collect();
    assert_eq!(defined, listed);
    assert_eq!(
        listed.len(),
        BYTES_TABLES.len() + U64_TABLES.len(),
        "a table listed twice"
    );
}

const LATER_BYTES: TableDefinition<&str, &[u8]> = TableDefinition::new("added_later");
const LATER_NUMBERS: TableDefinition<&str, u64> = TableDefinition::new("counted_later");
const LATER_EMPTY: TableDefinition<&str, &[u8]> = TableDefinition::new("empty_later");

fn unknown_to_maker(copy: &std::path::Path) -> Option<u64> {
    let db = Database::open(copy).unwrap();
    let txn = db.begin_read().unwrap();
    let state = txn.open_table(BACKUP_STATE).unwrap();
    state.get(UNKNOWN_TABLES).unwrap().map(|v| v.value())
}

/// After going back from a newer server the store has its tables: they are copied whole, and the
/// copy says so. This server restores none of it, and says why.
#[test]
fn tables_of_a_newer_server_are_copied_marked_and_not_restored() {
    let dir = tempfile::tempdir().unwrap();
    let store = populated(dir.path());
    let at = |n: &str| dir.path().join(n);
    store.snapshot_to(&at("before")).unwrap();
    assert_eq!(unknown_to_maker(&at("before")), None);

    let txn = store.db.begin_write().unwrap();
    let mut t = txn.open_table(LATER_BYTES).unwrap();
    t.insert("k", &b"v"[..]).unwrap();
    t.insert("none", &b""[..]).unwrap();
    drop(t);
    let mut t = txn.open_table(LATER_NUMBERS).unwrap();
    t.insert("n", 7).unwrap();
    drop(t);
    txn.open_table(LATER_EMPTY).unwrap();
    txn.commit().unwrap();
    store.snapshot_to(&at("one")).unwrap();
    // And a copy of the copy.
    let copied = Store::open(&at("one")).unwrap();
    copied.snapshot_to(&at("two")).unwrap();
    drop(copied);
    for copy in [at("one"), at("two")] {
        assert_eq!(unknown_to_maker(&copy), Some(3));
        let refused = format!("{:#}", inspect_snapshot(&copy).unwrap_err());
        assert!(refused.contains("\"added_later\""), "{refused}");
        assert!(refused.contains("use a newer one"), "{refused}");
        let db = Database::open(&copy).unwrap();
        assert_eq!(table_names(&db), table_names(store.db.raw()));
        assert_eq!(
            bytes_rows(&db, LATER_BYTES),
            bytes_rows(store.db.raw(), LATER_BYTES)
        );
        assert_eq!(u64_rows(&db, LATER_NUMBERS), [("n".into(), 7)]);
        assert!(bytes_rows(&db, LATER_EMPTY).is_empty());
    }
    // Not even by a caller that never looked.
    let copied = Store::open(&at("one")).unwrap();
    let moved = copied.move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()));
    let refused = format!("{:#}", moved.unwrap_err());
    assert!(refused.contains("use a newer one"), "{refused}");
    assert_eq!(bytes_rows(copied.db.raw(), LATER_BYTES).len(), 2);
}

/// The other way round: this server is the newer one, and an older one made the copy.
#[test]
fn a_copy_by_an_older_server_is_restored_whole_by_one_that_knows_its_tables() {
    let dir = tempfile::tempdir().unwrap();
    let store = populated(dir.path());
    let new = ["mail_body_counts", "mail_resub_queue", "slow_ledger_seen"];
    let txn = store.db.begin_write().unwrap();
    let mut t = txn.open_table(MAIL_BODY_COUNTS).unwrap();
    t.insert("k", &b"v"[..]).unwrap();
    drop(t);
    txn.open_table(SLOW_LEDGER_SEEN)
        .unwrap()
        .insert("n", 7)
        .unwrap();
    txn.commit().unwrap();
    let bytes = BYTES_TABLES.iter().copied();
    let bytes: Vec<_> = bytes.filter(|d| !new.contains(&d.name())).collect();
    let numbers = U64_TABLES.iter().copied();
    let numbers: Vec<_> = numbers.filter(|d| !new.contains(&d.name())).collect();
    let older = Known {
        bytes: &bytes,
        numbers: &numbers,
    };
    let copy = dir.path().join("copy");
    store.snapshot_by(&older, &copy).unwrap();
    stamp_snapshot(&copy, 1).unwrap();

    assert_eq!(inspect_snapshot(&copy).unwrap().unknown_to_maker, 3);
    let judged = dir.path().join("judged");
    std::fs::copy(&copy, &judged).unwrap();
    assert_eq!(judge_control_copy(Database::open(&judged).unwrap()), Ok(()));
    let restored = Store::open(&copy).unwrap();
    restored
        .move_to_new_host(&Identity::generate(), || Ok(HostKey::generate()))
        .unwrap();
    let (was, is) = (store.db.raw(), restored.db.raw());
    assert_eq!(table_names(is), table_names(was));
    assert_eq!(
        bytes_rows(is, MAIL_BODY_COUNTS),
        [("k".into(), b"v".to_vec())]
    );
    assert!(bytes_rows(is, MAIL_RESUB_QUEUE).is_empty());
    assert_eq!(u64_rows(is, SLOW_LEDGER_SEEN), [("n".into(), 7)]);
    for t in [SECRETS, TENANTS, BACKUP_COPIES] {
        assert_eq!(bytes_rows(is, t), bytes_rows(was, t), "{}", t.name());
    }
    // The mark was the copy's alone.
    drop(restored);
    assert_eq!(unknown_to_maker(&copy), None);
}

#[test]
fn a_table_that_cannot_be_copied_fails_the_snapshot_and_leaves_no_file() {
    use redb::MultimapTableDefinition;
    type Change = fn(&redb::WriteTransaction);
    let cases: [(&str, Change); 4] = [
        ("other_key", |w| {
            let t = TableDefinition::<u64, u64>::new("other_key");
            w.open_table(t).unwrap().insert(1, 1).unwrap();
        }),
        ("other_value", |w| {
            w.open_table(TableDefinition::<&str, &str>::new("other_value"))
                .unwrap();
        }),
        ("many", |w| {
            w.open_multimap_table(MultimapTableDefinition::<&str, &[u8]>::new("many"))
                .unwrap();
        }),
        // One we know, holding something else.
        ("usage", |w| {
            w.delete_table(USAGE).unwrap();
            w.open_table(TableDefinition::<&str, u64>::new("usage"))
                .unwrap();
        }),
    ];
    for (name, change) in cases {
        let dir = tempfile::tempdir().unwrap();
        let store = populated(dir.path());
        let txn = store.db.begin_write().unwrap();
        change(&txn);
        txn.commit().unwrap();
        let dst = dir.path().join("snap.redb");
        let err = format!("{:#}", store.snapshot_to(&dst).unwrap_err());
        assert!(err.contains(&format!("{name:?}")), "{err}");
        assert!(!dst.exists());
        // Such a store itself is a newer server's, too.
        drop(store);
        let src = dir.path().join("src.redb");
        let err = format!("{:#}", inspect_snapshot(&src).unwrap_err());
        assert!(err.contains(&format!("{name:?}")), "{err}");
        assert!(err.contains("use a newer one"), "{err}");
        let judged = judge_control_copy(Database::open(&src).unwrap());
        assert!(matches!(judged, Err(CopyFault::Unknown(_))), "{judged:?}");
    }
}

#[test]
fn a_snapshot_never_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    let store = populated(dir.path());
    let dst = dir.path().join("snap.redb");
    std::fs::write(&dst, b"keep me").unwrap();
    assert!(store.snapshot_to(&dst).is_err());
    assert_eq!(std::fs::read(&dst).unwrap(), b"keep me");
    // Repeat into a fresh name works, and a second snapshot of the same store too.
    store.snapshot_to(&dir.path().join("a.redb")).unwrap();
    store.snapshot_to(&dir.path().join("b.redb")).unwrap();
}

#[test]
fn an_empty_store_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("e.redb")).unwrap();
    let dst = dir.path().join("snap.redb");
    store.snapshot_to(&dst).unwrap();
    assert!(
        Store::open(&dst)
            .unwrap()
            .list_projects()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_copy_missing_rows_fails_the_snapshot() {
    assert!(super::super::snapshot::same_rows("t", 3, 3).is_ok());
    let err = super::super::snapshot::same_rows("t", 2, 3).unwrap_err();
    assert!(err.to_string().contains("\"t\""), "{err}");
}
