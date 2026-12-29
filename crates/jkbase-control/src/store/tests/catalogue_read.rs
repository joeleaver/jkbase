//! P0-CAT-3: a row that can't be read costs its own thing's backups, and nothing else; and never is it
//! "there is none" where that would delete, retire, bill or start paid copies twice.

use super::disk_backup::{begin, copy, row, set, store};
use super::*;
use jkbase_backup::{ItemId, ItemKind};
use test_support::{BadRow, plant_item_row, plant_project_row, raw_item_row};

fn sent(name: &str) -> SentObject {
    SentObject {
        name: name.into(),
        version_id: "v".into(),
    }
}

fn now() -> u64 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()
}

/// The database's item of `id`, copied once.
fn db(s: &Store, id: &str) -> ItemId {
    s.set_deployed_tier(id, "colocated").unwrap();
    let item = db_item(s, id).unwrap();
    s.record_backup_copy(&item, sent(&format!("r/db-{id}")), 1)
        .unwrap();
    item
}

fn db_item(s: &Store, id: &str) -> Result<ItemId> {
    let db = s.db_incarnation(id).unwrap().unwrap();
    s.db_backup_item(id, &db.project_generation, &db.incarnation)
}

/// The disk's item of `id`, copied once.
fn disk(s: &Store, id: &str) -> ItemId {
    set(s, id, true);
    let item = begin(s, id).unwrap();
    copy(s, &item, "r/disk", 1 << 33).unwrap();
    item
}

fn retired(s: &Store, item: &ItemId) -> bool {
    let row = s.get_backup_item(item).unwrap().unwrap();
    row.retired_unix.is_some()
}

/// It holds up no delete, and lets no copy go before it can be read.
#[test]
fn a_deleted_things_item_is_retired_once_it_can_be_read() {
    for bad in BadRow::ALL {
        let (s, _d) = store();
        project(&s, "alpha", "t");
        let (disk, db) = (disk(&s, "alpha"), db(&s, "alpha"));
        let mend = bad.plant(&s, &disk);
        let was = raw_item_row(&s, &disk);
        assert!(s.delete_project("alpha").unwrap(), "{bad:?}");
        assert!(retired(&s, &db));
        let mut both = [disk, db];
        both.sort_by_key(|i| i.to_hex());
        assert_eq!(s.pending_retire_notes().unwrap(), both, "{bad:?}");
        if bad == BadRow::Item {
            assert_eq!(raw_item_row(&s, &disk), was, "left as it is");
            assert!(s.retire_queued(&disk).is_err());
            assert_eq!(s.pending_retire_notes().unwrap(), both);
            mend();
            assert!(s.retire_queued(&disk).unwrap().is_some());
        } else {
            mend();
        }
        assert!(retired(&s, &disk), "{bad:?}");
        assert_eq!(s.pending_retire_notes().unwrap(), both);
        assert_eq!(s.list_backup_copies(&disk).unwrap().len(), 1);
    }
}

/// A row that says nothing may be the dropped database's. If it turns out to be another thing's, that
/// keeps its copies.
#[test]
fn what_is_live_after_all_is_not_retired() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let (disk, db) = (disk(&s, "alpha"), db(&s, "alpha"));
    let was = raw_item_row(&s, &disk);
    plant_item_row(&s, &disk, b"{");
    s.record_db_dropped("alpha").unwrap();
    assert!(s.pending_retire_notes().unwrap().contains(&disk));
    plant_item_row(&s, &disk, &was);
    assert_eq!(s.retire_queued(&disk).unwrap(), None);
    assert_eq!(s.pending_retire_notes().unwrap(), [db]);
    assert!(!retired(&s, &disk));
    assert_eq!(begin(&s, "alpha"), Some(disk));
}

/// A row that says what it is of is held up by nothing but that thing's end.
#[test]
fn a_dropped_database_queues_no_other_things_item() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let (disk, db) = (disk(&s, "alpha"), db(&s, "alpha"));
    let _ = BadRow::Item.plant(&s, &disk);
    s.record_db_dropped("alpha").unwrap();
    assert_eq!(s.pending_retire_notes().unwrap(), [db]);
}

/// A database's copies go on beside any bad row, of its own project or another's; its own item, bad, is
/// an error and gets no second one.
#[test]
fn a_bad_row_stops_no_other_things_copies() {
    for bad in BadRow::ALL {
        let (s, _d) = store();
        project(&s, "alpha", "t");
        project(&s, "beta", "u");
        let (disk, a) = (disk(&s, "alpha"), db(&s, "alpha"));
        let b = db(&s, "beta");
        let _ = bad.plant(&s, &disk);
        for (id, item) in [("alpha", a), ("beta", b)] {
            assert_eq!(db_item(&s, id).unwrap(), item, "{bad:?}");
            assert!(s.may_send_backup_copy(&item, 5).unwrap(), "{bad:?}");
        }
        let _ = BadRow::Item.plant(&s, &a);
        assert!(db_item(&s, "alpha").is_err());
        let live = s.live_backup_items(&row(&s, "alpha")).unwrap();
        assert_eq!(live.read.len() + live.unread.len(), 2, "none made anew");
        assert_eq!(db_item(&s, "beta").unwrap(), b);
    }
}

/// Never free, and never paid for a second time: what the owner pays is an error then.
#[test]
fn a_disk_that_cant_be_read_is_neither_free_nor_billed_twice() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let item = disk(&s, "alpha");
    let billed = |s: &Store| s.disk_billed(&row(s, "alpha"), now() + 3_600);
    let price = Some(jkbase_common::disk_backup::PRICING.micro_usd_per_gb_month);
    let on = |s: &Store| {
        let generation = row(s, "alpha").generation.unwrap();
        s.set_disk_backup("alpha", &generation, price)
    };
    for bad in [BadRow::Item, BadRow::Copy] {
        let mend = bad.plant(&s, &item);
        assert!(billed(&s).is_err(), "{bad:?}");
        mend();
        assert_eq!(billed(&s).unwrap().len(), 1);
    }
    let was = raw_item_row(&s, &item);
    for row_of in [b"{".as_slice(), br#"{"kind":"disk"}"#] {
        plant_item_row(&s, &item, row_of);
        assert!(billed(&s).is_err());
        assert!(on(&s).is_err(), "it may be on already");
        assert!(s.disk_backup_on(&row(&s, "alpha")).is_err());
    }
    plant_item_row(&s, &item, &was);
    let live = s.live_backup_items(&row(&s, "alpha")).unwrap();
    assert_eq!((live.read.len(), live.unread.len()), (1, 0));
}

/// The store opens, and lists the other projects.
#[test]
fn the_store_opens_with_bad_rows() {
    let (s, d) = store();
    for id in ["alpha", "beta"] {
        project(&s, id, "t");
        s.set_deployed_tier(id, "colocated").unwrap();
    }
    let item = disk(&s, "alpha");
    let _ = BadRow::Copy.plant(&s, &item);
    let _ = BadRow::Upload.plant(&s, &item);
    plant_project_row(&s, "beta", b"{");
    // As from before copies were found by their record, and databases had a row of their own.
    let txn = s.db.begin_write().unwrap();
    txn.delete_table(BACKUP_COPIES_BY_RECORD).unwrap();
    txn.delete_table(DB_INCARNATIONS).unwrap();
    txn.commit().unwrap();
    drop(s);
    let s = Store::open(&d.path().join("c.redb")).unwrap();
    let all = s.projects_read().unwrap();
    assert_eq!((all.read.len(), all.read[0].id.as_str()), (1, "alpha"));
    assert_eq!(all.unread, ["beta"]);
    assert!(s.db_incarnation("alpha").unwrap().is_some());
    assert!(s.get_backup_item(&item).unwrap().is_some());
}

/// What says whose it is stands for that alone; one can be read goes before one that can't.
#[test]
fn a_bad_row_is_believed_as_far_as_it_goes() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let generation = row(&s, "alpha").generation.unwrap();
    let item = disk(&s, "alpha");
    let live = || s.live_backup_items(&row(&s, "alpha")).unwrap();
    let another = format!(r#"{{"kind":"disk","project_generation":"not-{generation}"}}"#);
    plant_item_row(&s, &item, another.as_bytes());
    assert!(live().unread.is_empty(), "an earlier incarnation's");
    plant_item_row(&s, &item, br#"{"kind":"disk","retired_unix":5}"#);
    assert!(live().unread.is_empty(), "retired");
    plant_item_row(&s, &item, br#"{"kind":"a newer one","what":"else"}"#);
    let l = live();
    assert_eq!((l.unread.len(), l.unread[0].kind), (1, None));
    assert!(matches!(l.disk(), Found::None), "it is of something else");
    plant_item_row(&s, &item, b"{");
    assert!(matches!(live().disk(), Found::Unread(id) if id == item));
    let files = Which::Kind(ItemKind::Files);
    assert!(matches!(live().find(files), Found::None));
}

/// One that doesn't say whose it is goes with the project it was found in: whoever has that name next isn't
/// kept from copying a disk by it, not even once that one is deleted too.
#[test]
fn a_bad_row_isnt_held_against_the_names_next_owner() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let old = disk(&s, "alpha");
    plant_item_row(&s, &old, b"{");
    for tenant in ["u", "v"] {
        assert!(s.delete_project("alpha").unwrap());
        assert!(s.pending_retire_notes().unwrap().contains(&old));
        project(&s, "alpha", tenant);
        let live = s.live_backup_items(&row(&s, "alpha")).unwrap();
        assert!(live.unread.is_empty() && live.read.is_empty(), "{tenant}");
        set(&s, "alpha", true);
        assert!(begin(&s, "alpha").is_some_and(|new| new != old));
    }
}
