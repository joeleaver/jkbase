use super::*;
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::disk_backup::{FIRST_MICRO_USD_PER_GB_MONTH, PRICING};
use test_support::edit_backup_item;

pub(super) fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

pub(super) fn row(s: &Store, id: &str) -> Project {
    s.get_project(id).unwrap().unwrap()
}

pub(super) fn set(s: &Store, id: &str, on: bool) -> DiskBackupChange {
    let generation = row(s, id).generation.unwrap();
    let price = PRICING.micro_usd_per_gb_month;
    s.set_disk_backup(id, &generation, on.then_some(price))
        .unwrap()
}

pub(super) fn begin(s: &Store, id: &str) -> Option<ItemId> {
    s.disk_backup_item(id, &row(s, id).generation.unwrap())
        .unwrap()
}

pub(super) fn copy(s: &Store, item: &ItemId, name: &str, bytes: u64) -> Result<()> {
    let record = SentObject {
        name: name.into(),
        version_id: "v".into(),
    };
    let main = CopyFile {
        file_id: name.into(),
        version_id: "v".into(),
        sealed_size: 1,
        sealed_sha256: String::new(),
        inner_size: 1,
        encoding: "none".into(),
        data_size: 1 << 33,
        data_sha256: String::new(),
    };
    s.record_disk_copy(item, record, 1, main, bytes)
}

#[test]
fn off_by_default_and_each_change_is_told_once() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    assert_eq!(s.disk_backup_on(&row(&s, "alpha")).unwrap(), None);
    assert_eq!(begin(&s, "alpha"), None, "no copy while off");
    assert_eq!(set(&s, "alpha", false), DiskBackupChange::None);
    assert_eq!(set(&s, "alpha", true), DiskBackupChange::TurnedOn);
    let item = begin(&s, "alpha").unwrap();
    assert_eq!(set(&s, "alpha", true), DiskBackupChange::None);
    assert_eq!(begin(&s, "alpha"), Some(item));
    assert!(s.disk_backup_on(&row(&s, "alpha")).unwrap().is_some());
}

/// "On" names the price: while off today's, while on the one agreed to, so that whichever of them an
/// off gets ahead of, nothing starts at a price nobody saw. One the row doesn't say is the first.
#[test]
fn on_only_at_the_price_agreed_to() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = row(&s, "alpha").generation.unwrap();
    let on = |price| s.set_disk_backup("alpha", &g, Some(price)).unwrap();
    let price = || {
        let on = s.disk_backup_on(&row(&s, "alpha")).unwrap();
        on.map(|on| on.micro_usd_per_gb_month)
    };
    let today = PRICING.micro_usd_per_gb_month;
    assert_eq!(on(today - 1), DiskBackupChange::OtherPrice);
    assert_eq!(price(), None, "nothing was turned on");
    assert_eq!(on(today), DiskBackupChange::TurnedOn);
    assert_eq!(price(), Some(today));

    let item = begin(&s, "alpha").unwrap();
    let kept = |p| edit_backup_item(&s, &item, |i| i.agreed_micro_usd_per_gb_month = p);
    kept(Some(7));
    assert_eq!(price(), Some(7));
    assert_eq!(on(today), DiskBackupChange::OtherPrice);
    assert_eq!(on(7), DiskBackupChange::None);
    kept(None);
    assert_eq!(price(), Some(FIRST_MICRO_USD_PER_GB_MONTH));
    kept(Some(7));
    set(&s, "alpha", false);
    assert_eq!(on(7), DiskBackupChange::OtherPrice, "that was then");
    assert_eq!(price(), None);
}

/// Off retires the item, so its copies go; on again is a new one, never the retired one revived.
/// Turned off before any copy, there is nothing to say goodbye to.
#[test]
fn off_retires_the_item_and_on_again_makes_another() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    set(&s, "alpha", true);
    assert_eq!(set(&s, "alpha", false), DiskBackupChange::TurnedOff);
    assert!(s.pending_retire_notes().unwrap().is_empty());
    assert!(s.list_backup_items("alpha").unwrap().is_empty());

    set(&s, "alpha", true);
    let first = begin(&s, "alpha").unwrap();
    let g = row(&s, "alpha").generation.unwrap();
    let files = s.backup_item("alpha", &g, ItemKind::Files, "f").unwrap();
    set(&s, "alpha", false);
    assert_eq!(s.pending_retire_notes().unwrap(), [first]);
    assert_eq!(begin(&s, "alpha"), None);
    set(&s, "alpha", true);
    let second = begin(&s, "alpha").unwrap();
    assert_ne!(second, first);
    let what = |i| s.get_backup_item(i).unwrap().unwrap().what;
    assert_ne!(what(&first), what(&second));
    let files = s.get_backup_item(&files).unwrap().unwrap();
    assert_eq!(files.retired_unix, None, "nothing else is turned off");
}

/// A delete turns it off, and whoever registers the slug next starts off. A change meant for the
/// project that was there doesn't reach the new one.
#[test]
fn a_reregistered_project_starts_off_and_takes_no_old_change() {
    for tombstone in [false, true] {
        let (s, _d) = store();
        project(&s, "alpha", "a");
        let old = row(&s, "alpha").generation.unwrap();
        set(&s, "alpha", true);
        let item = begin(&s, "alpha").unwrap();
        if tombstone {
            s.tombstone_project("alpha").unwrap().unwrap();
            s.clear_project_tombstone("alpha").unwrap();
        } else {
            s.delete_project("alpha").unwrap();
        }
        assert_eq!(s.pending_retire_notes().unwrap(), [item]);
        for on in [Some(PRICING.micro_usd_per_gb_month), None] {
            assert!(s.set_disk_backup("alpha", &old, on).is_err(), "gone");
        }
        project(&s, "alpha", "b");
        assert_eq!(s.disk_backup_on(&row(&s, "alpha")).unwrap(), None);
        for on in [Some(PRICING.micro_usd_per_gb_month), None] {
            assert!(s.set_disk_backup("alpha", &old, on).is_err(), "another's");
        }
        assert!(s.disk_backup_item("alpha", &old).is_err());
        assert_eq!(begin(&s, "alpha"), None);
    }
}

/// Only the setting makes a disk's item: any other way in would start a paid backup.
#[test]
fn nothing_else_turns_it_on() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = row(&s, "alpha").generation.unwrap();
    assert!(s.backup_item("alpha", &g, ItemKind::Disk, "d").is_err());
    assert!(
        s.note_backup_item("alpha", &g, ItemKind::Disk, "d")
            .is_err()
    );
    // The project's row isn't where it is kept, so no write of a stale row changes it.
    set(&s, "alpha", true);
    s.update_project(&row(&s, "alpha")).unwrap();
    assert!(s.disk_backup_on(&row(&s, "alpha")).unwrap().is_some());
}

/// A server from before disk backups reads the rows, and its control-store copies know every table.
#[test]
fn an_older_server_reads_what_is_kept() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    set(&s, "alpha", true);
    let item = begin(&s, "alpha").unwrap();
    let kept = serde_json::to_value(s.get_backup_item(&item).unwrap().unwrap()).unwrap();
    let mut keys: Vec<_> = kept.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    // An older server ignores the agreed price, and drops it when it writes the row.
    let known = [
        "agreed_micro_usd_per_gb_month",
        "created_unix",
        "kind",
        "project_generation",
        "project_id",
        "retire_note",
        "retired_unix",
        "tenant_id",
        "what",
    ];
    assert_eq!(keys, known);
}

/// An upload counts from its start, as one with the copy it becomes, for its tenant even once its item
/// is retired; a retired item gets none.
#[test]
fn an_upload_counts_from_its_start_and_once() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    set(&s, "alpha", true);
    let first = begin(&s, "alpha").unwrap();
    let upload = |item: &ItemId, file: &str| s.begin_backup_upload(item, file, 2).unwrap();
    assert!(upload(&first, "f1"));
    copy(&s, &first, "f1", 1).unwrap();
    assert!(s.may_send_backup_copy(&first, 2).unwrap(), "counted twice");
    assert!(upload(&first, "f2"));
    assert!(!upload(&first, "f3"));
    // Another file's record leaves it counted.
    copy(&s, &first, "f1-again", 1).unwrap();
    assert!(!s.may_send_backup_copy(&first, 3).unwrap());
    set(&s, "alpha", false);
    assert!(!upload(&first, "f4"));
    set(&s, "alpha", true);
    let second = begin(&s, "alpha").unwrap();
    assert!(!upload(&second, "f5"), "off and on buys more");
}

/// The last upload that came to nothing, of this item alone, until a day has gone by; a copy is none.
#[test]
fn an_upload_without_a_copy_is_known_for_a_day() {
    let (s, _d) = store();
    for id in ["alpha", "beta"] {
        project(&s, id, "t");
        set(&s, id, true);
    }
    let (item, other) = (begin(&s, "alpha").unwrap(), begin(&s, "beta").unwrap());
    let begun = |now: u64| s.unrecorded_upload(&item, now).unwrap();
    let before = now_unix();
    assert_eq!(begun(before), None);
    assert!(s.begin_backup_upload(&other, "f0", 2).unwrap());
    assert!(s.begin_backup_upload(&item, "f1", 2).unwrap());
    let at = begun(now_unix()).unwrap();
    assert!((before..=now_unix()).contains(&at));
    // Another file's copy, sent later, neither is it nor hides it.
    copy(&s, &item, "f2", 1).unwrap();
    assert_eq!(begun(now_unix()), Some(at));
    assert_eq!(begun(at + DAY_SECS + 1), None);
    // From a clock that was ahead.
    assert_eq!(begun(at - 2 * CLOCK_SLACK_SECS), None);
    copy(&s, &item, "f1", 1).unwrap();
    assert_eq!(begun(now_unix()), None);
}

#[test]
fn a_disk_copy_says_what_it_is_billed_on_and_no_other_does() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    set(&s, "alpha", true);
    let disk = begin(&s, "alpha").unwrap();
    let r = SentObject {
        name: "r".into(),
        version_id: "v".into(),
    };
    assert!(s.record_backup_copy(&disk, r, 1).is_err());
    let g = row(&s, "alpha").generation.unwrap();
    let mail = s.backup_item("alpha", &g, ItemKind::Mail, "m").unwrap();
    assert!(copy(&s, &mail, "m1", 5).is_err());
    copy(&s, &disk, "d1", 5).unwrap();
}
