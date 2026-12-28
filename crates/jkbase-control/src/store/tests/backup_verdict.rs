use super::*;
use jkbase_backup::{ItemId, ItemKind};

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

fn sent(name: &str) -> SentObject {
    SentObject {
        name: name.into(),
        version_id: "v1".into(),
    }
}

/// A Files item of `alpha` with a Nightly copy `r/n` at seq 42 and an Hourly one `r/h` at 50.
fn files_copies(s: &Store) -> ItemId {
    project(s, "alpha", "t");
    let g = s.project_generation("alpha").unwrap().unwrap();
    let item = s
        .backup_item("alpha", &g, ItemKind::Files, "files")
        .unwrap();
    s.record_files_copy(&item, sent("r/n"), 10, 42, CopySchedule::Nightly, None)
        .unwrap();
    s.record_files_copy(&item, sent("r/h"), 11, 50, CopySchedule::Hourly, None)
        .unwrap();
    item
}

fn verdict(s: &Store, record: &str) -> Option<CopyVerdict> {
    let item = s.list_backup_items("alpha").unwrap()[0].0;
    s.list_backup_copies(&item)
        .unwrap()
        .into_iter()
        .find(|c| c.record.name == record)
        .unwrap()
        .verdict
}

#[test]
fn a_good_files_verdict_confirms_the_catalogues_seq() {
    let (s, _d) = store();
    files_copies(&s);
    assert_eq!(
        s.record_copy_verdict("r/n", "v1", false, 100).unwrap(),
        VerdictOutcome::Recorded
    );
    assert_eq!(
        s.confirmed_index_seq("alpha").unwrap(),
        None,
        "bad confirms nothing"
    );
    assert_eq!(
        s.record_copy_verdict("r/n", "v1", true, 200).unwrap(),
        VerdictOutcome::Recorded
    );
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), Some(42));
    assert_eq!(verdict(&s, "r/n"), Some(CopyVerdict::new(true, 200)));
    // A late or replayed report can't overwrite a newer verdict.
    assert_eq!(
        s.record_copy_verdict("r/n", "v1", false, 150).unwrap(),
        VerdictOutcome::Superseded
    );
    assert_eq!(verdict(&s, "r/n").unwrap().checked_unix, 200);
    // Exactly that record version, or nothing.
    assert_eq!(
        s.record_copy_verdict("r/n", "v2", true, 300).unwrap(),
        VerdictOutcome::UnknownCopy
    );
    assert_eq!(
        s.record_copy_verdict("r/x", "v1", true, 300).unwrap(),
        VerdictOutcome::UnknownCopy
    );
}

#[test]
fn an_hourly_copy_never_takes_a_verdict() {
    let (s, _d) = store();
    files_copies(&s);
    assert_eq!(
        s.record_copy_verdict("r/h", "v1", true, 100).unwrap(),
        VerdictOutcome::NotNightly
    );
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), None);
    assert_eq!(verdict(&s, "r/h"), None);
}

#[test]
fn a_retired_items_verdict_is_refused() {
    let (s, _d) = store();
    files_copies(&s);
    s.tombstone_project("alpha").unwrap().unwrap();
    assert_eq!(
        s.record_copy_verdict("r/n", "v1", true, 100).unwrap(),
        VerdictOutcome::Retired
    );
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), None);
    // Nor does the recreated slug pick it up.
    s.clear_project_tombstone("alpha").unwrap();
    project(&s, "alpha", "t");
    assert_eq!(
        s.record_copy_verdict("r/n", "v1", true, 100).unwrap(),
        VerdictOutcome::Retired
    );
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), None);
}

#[test]
fn a_stale_generation_verdict_is_refused() {
    let (s, _d) = store();
    let item = files_copies(&s);
    // An item left un-retired from another incarnation (no API makes one; the check must
    // hold anyway).
    {
        let txn = s.db.begin_write().unwrap();
        {
            let mut items = txn.open_table(BACKUP_ITEMS).unwrap();
            let key = item.to_hex();
            let mut row: BackupItem =
                serde_json::from_slice(items.get(key.as_str()).unwrap().unwrap().value()).unwrap();
            row.project_generation = "an-older-one".into();
            items
                .insert(key.as_str(), serde_json::to_vec(&row).unwrap().as_slice())
                .unwrap();
        }
        txn.commit().unwrap();
    }
    assert_eq!(
        s.record_copy_verdict("r/n", "v1", true, 100).unwrap(),
        VerdictOutcome::StaleGeneration
    );
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), None);
    assert_eq!(verdict(&s, "r/n"), None);
}

#[test]
fn only_files_copies_carry_a_seq_and_only_they_confirm() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = s.project_generation("alpha").unwrap().unwrap();
    let mail = s.backup_item("alpha", &g, ItemKind::Mail, "mail").unwrap();
    let files = s
        .backup_item("alpha", &g, ItemKind::Files, "files")
        .unwrap();
    assert!(
        s.record_files_copy(&mail, sent("r/a"), 1, 7, CopySchedule::Nightly, None)
            .is_err()
    );
    assert!(s.record_backup_copy(&files, sent("r/b"), 1).is_err());
    s.record_backup_copy(&mail, sent("r/m"), 1).unwrap();
    // One record name is one copy.
    assert!(
        s.record_files_copy(&files, sent("r/m"), 2, 7, CopySchedule::Nightly, None)
            .is_err()
    );
    assert_eq!(
        s.record_copy_verdict("r/m", "v1", true, 100).unwrap(),
        VerdictOutcome::Recorded
    );
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), None);
}

#[test]
fn copies_from_before_the_verdict_fields_read_back_and_are_indexed_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.redb");
    let s = Store::open(&path).unwrap();
    project(&s, "alpha", "t");
    let g = s.project_generation("alpha").unwrap().unwrap();
    let item = s.backup_item("alpha", &g, ItemKind::Database, "x");
    assert!(item.is_err(), "databases go through db_backup_item");
    let item = s.backup_item("alpha", &g, ItemKind::Mail, "mail").unwrap();
    // A row as an older binary wrote it, with no by-record entry.
    let old = serde_json::json!({
        "item": item,
        "record": {"name": "r/old", "version_id": "v1"},
        "taken_unix": 5,
        "sent_unix": 6,
    });
    {
        let txn = s.db.begin_write().unwrap();
        txn.open_table(BACKUP_COPIES)
            .unwrap()
            .insert(
                format!("{item}:{:020}:r/old", 5).as_str(),
                serde_json::to_vec(&old).unwrap().as_slice(),
            )
            .unwrap();
        txn.commit().unwrap();
    }
    let copy = &s.list_backup_copies(&item).unwrap()[0];
    assert_eq!(
        (copy.index_seq, copy.schedule, copy.verdict),
        (None, CopySchedule::Nightly, None)
    );
    assert_eq!(
        s.record_copy_verdict("r/old", "v1", true, 9).unwrap(),
        VerdictOutcome::UnknownCopy
    );
    drop(s);
    let s = Store::open(&path).unwrap();
    assert_eq!(
        s.record_copy_verdict("r/old", "v1", true, 9).unwrap(),
        VerdictOutcome::Recorded
    );
}

/// A report's verdicts together come to what they would one by one; and one row that can't be
/// recorded leaves none of them, so the caller knows to go one by one.
#[test]
fn verdicts_together_do_what_each_would_alone() {
    let (s, _d) = store();
    let item = files_copies(&s);
    let rows = [
        ("r/x", "v1", CopyVerdict::new(true, 100)),
        ("r/h", "v1", CopyVerdict::new(true, 100)),
        ("r/n", "v1", CopyVerdict::new(true, 100)),
        ("r/n", "v1", CopyVerdict::new(false, 90)),
    ];
    use VerdictOutcome::*;
    assert_eq!(
        s.record_copy_verdicts(&rows).unwrap(),
        [UnknownCopy, NotNightly, Recorded, Superseded]
    );
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), Some(42));
    // A Files copy with no sequence of its own, as no release wrote, is an error.
    s.record_files_copy(&item, sent("r/none"), 12, 60, CopySchedule::Nightly, None)
        .unwrap();
    let txn = s.db.begin_write().unwrap();
    {
        let by_record = txn.open_table(BACKUP_COPIES_BY_RECORD).unwrap();
        let key = by_record.get("r/none").unwrap().unwrap().value().to_vec();
        let key = String::from_utf8(key).unwrap();
        let mut copies = txn.open_table(BACKUP_COPIES).unwrap();
        let row = copies.get(key.as_str()).unwrap().unwrap().value().to_vec();
        let mut row: BackupCopy = serde_json::from_slice(&row).unwrap();
        row.index_seq = None;
        let row = serde_json::to_vec(&row).unwrap();
        copies.insert(key.as_str(), row.as_slice()).unwrap();
    }
    txn.commit().unwrap();
    let rows = [
        ("r/n", "v1", CopyVerdict::new(false, 300)),
        ("r/none", "v1", CopyVerdict::new(true, 300)),
    ];
    assert!(s.record_copy_verdicts(&rows).is_err());
    assert!(verdict(&s, "r/n").unwrap().good);
}

/// How far the check went is kept, also when a report says it only later, of the same check; and a row from
/// before it was kept is read as one that doesn't say.
#[test]
fn how_far_a_check_went_is_kept() {
    let (s, _d) = store();
    files_copies(&s);
    let plain = CopyVerdict::new(true, 100);
    let far = CopyVerdict {
        newest_may_be_missing: true,
        whole_store: true,
        ..plain
    };
    let row = serde_json::to_string(&plain).unwrap();
    assert_eq!(row, r#"{"good":true,"checked_unix":100}"#);
    assert_eq!(serde_json::from_str::<CopyVerdict>(&row).unwrap(), plain);
    use VerdictOutcome::*;
    for (said, outcome) in [(plain, Recorded), (far, Recorded), (far, Superseded)] {
        let done = s.record_copy_verdicts(&[("r/n", "v1", said)]).unwrap();
        assert_eq!(done, [outcome]);
        assert_eq!(verdict(&s, "r/n"), Some(said));
    }
}

/// Only the newest copy of the database there is now counts.
#[test]
fn a_databases_newest_copy_found_bad_is_told() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    s.set_deployed_tier("alpha", "colocated").unwrap();
    let p = s.get_project("alpha").unwrap().unwrap();
    let db = s.db_incarnation("alpha").unwrap().unwrap();
    let item = s
        .db_backup_item("alpha", &db.project_generation, &db.incarnation)
        .unwrap();
    s.record_backup_copy(&item, sent("r/1"), 10).unwrap();
    let now = 1_000_000_000_000;
    assert_eq!(s.db_copy_found_bad(&p, now).unwrap(), None);
    s.record_copy_verdict("r/1", "v1", false, 100).unwrap();
    assert_eq!(s.db_copy_found_bad(&p, now).unwrap(), Some(100));
    s.record_backup_copy(&item, sent("r/2"), 20).unwrap();
    assert_eq!(s.db_copy_found_bad(&p, now).unwrap(), None);
}
