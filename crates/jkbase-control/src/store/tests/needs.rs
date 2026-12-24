//! The list of needs and its file: the file is never behind the store, survives repeats, and is
//! written again from the store.

use super::*;
use jkbase_common::needs::{EDGE, MAILBOXES, Need, PLATFORM_MAIL_DOMAIN, SERVER};

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

const EMPTY: &str = "jkbase-needs v1\nend 0\n";
const BOTH: &str = "jkbase-needs v1\nmailboxes server,edge\nplatform-mail-domain server\nend 2\n";

#[test]
fn an_empty_store_writes_an_empty_list() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("c.redb")).unwrap();
    let file = dir.path().join(NEEDS_FILE);
    assert!(store.write_needs_file(&file).unwrap().is_empty());
    assert_eq!(read(&file), EMPTY);
}

#[test]
fn needs_reach_the_file_and_come_back_from_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("c.redb");
    let file = dir.path().join(NEEDS_FILE);
    {
        let store = Store::open(&db).unwrap();
        store.add_need(&file, &MAILBOXES, 5).unwrap();
        store.add_need(&file, &PLATFORM_MAIL_DOMAIN, 6).unwrap();
        // Again: nothing new, and the first date stays.
        store.add_need(&file, &MAILBOXES, 9).unwrap();
        assert_eq!(read(&file), BOTH);
        assert_eq!(store.needs().unwrap()[0].added_unix, 5);
        // Damaged or lost, a start writes it again.
        std::fs::write(&file, "jkbase-ne").unwrap();
        store.write_needs_file(&file).unwrap();
        assert_eq!(read(&file), BOTH);
        // The offline way refuses a store in use.
        assert!(write_needs_file_offline(&db, &file).is_err());
    }
    std::fs::remove_file(&file).unwrap();
    assert_eq!(write_needs_file_offline(&db, &file).unwrap().len(), 2);
    assert_eq!(read(&file), BOTH);
}

#[test]
fn a_need_whose_file_cannot_be_written_is_not_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("c.redb")).unwrap();
    let nowhere = dir.path().join("missing").join(NEEDS_FILE);
    assert!(store.add_need(&nowhere, &MAILBOXES, 1).is_err());
    assert!(store.needs().unwrap().is_empty());
}

#[test]
fn a_need_keeps_the_services_another_build_bound() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("c.redb")).unwrap();
    let file = dir.path().join(NEEDS_FILE);
    let edge_only = Need {
        name: "x",
        services: &[EDGE],
    };
    let server_only = Need {
        name: "x",
        services: &[SERVER],
    };
    store.add_need(&file, &edge_only, 1).unwrap();
    store.add_need(&file, &server_only, 2).unwrap();
    assert_eq!(read(&file), "jkbase-needs v1\nx edge,server\nend 1\n");
}

#[test]
fn a_store_from_before_the_table_needs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("c.redb");
    drop(Database::create(&db).unwrap());
    let file = dir.path().join(NEEDS_FILE);
    assert!(write_needs_file_offline(&db, &file).unwrap().is_empty());
    assert_eq!(read(&file), EMPTY);
}

#[test]
fn an_unreadable_need_is_an_error_not_a_shorter_list() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("c.redb")).unwrap();
    let file = dir.path().join(NEEDS_FILE);
    store.add_need(&file, &MAILBOXES, 1).unwrap();
    let txn = store.db.begin_write().unwrap();
    txn.open_table(NEEDS)
        .unwrap()
        .insert("y", b"{}".as_slice())
        .unwrap();
    txn.commit().unwrap();
    assert!(store.needs().is_err());
    assert!(store.write_needs_file(&file).is_err());
    assert!(
        read(&file).contains("mailboxes"),
        "the file stays as it was"
    );
}

/// While one store replaces another, the file speaks for both.
#[test]
fn a_swap_of_stores_never_leaves_the_file_behind_either() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(NEEDS_FILE);
    let new = [StoreNeed {
        name: "mailboxes".into(),
        services: vec!["server".into(), "edge".into()],
        added_unix: 1,
    }];
    let new_alone = "jkbase-needs v1\nmailboxes server,edge\nend 1\n";
    // A new machine; and one whose server ran on an empty store.
    for was in [None, Some(EMPTY)] {
        let _ = std::fs::remove_file(&file);
        if let Some(t) = was {
            std::fs::write(&file, t).unwrap();
        }
        let swap = NeedsSwap::begin(file.clone()).unwrap();
        swap.both(&new).unwrap();
        assert_eq!(read(&file), new_alone);
        swap.undo().unwrap();
        assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), was);
    }
    let was = "jkbase-needs v1\nmailboxes server,later\nold edge\nend 2\n";
    std::fs::write(&file, was).unwrap();
    let swap = NeedsSwap::begin(file.clone()).unwrap();
    swap.both(&new).unwrap();
    assert_eq!(
        read(&file),
        "jkbase-needs v1\nmailboxes server,later,edge\nold edge\nend 2\n"
    );
    swap.undo().unwrap();
    assert_eq!(read(&file), was);
    swap.both(&[]).unwrap();
    assert_eq!(read(&file), was, "a store without needs takes none away");
    swap.done(&new).unwrap();
    assert_eq!(read(&file), new_alone);
    // One that isn't whole refuses every start: it stays until the new store is live.
    for torn in [
        "",
        "jkbase-needs v1\nold edge\n",
        "jkbase-needs v1\nold edge\nend 2\n",
    ] {
        std::fs::write(&file, torn).unwrap();
        let swap = NeedsSwap::begin(file.clone()).unwrap();
        swap.both(&new).unwrap();
        assert_eq!(read(&file), torn);
        swap.done(&new).unwrap();
        assert_eq!(read(&file), new_alone);
    }
}
