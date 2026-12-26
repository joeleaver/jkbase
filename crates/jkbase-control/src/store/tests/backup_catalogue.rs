use super::*;
use jkbase_backup::{ItemId, ItemKind};

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

fn generation(store: &Store, id: &str) -> String {
    store.project_generation(id).unwrap().unwrap()
}

fn sent(name: &str) -> SentObject {
    SentObject {
        name: name.into(),
        version_id: "v".into(),
    }
}

const DAY: u64 = 24 * 3600;

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn an_item_is_made_once_per_thing_and_only_for_its_incarnation() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let a = s.backup_item("alpha", &g, ItemKind::Mail, "mail").unwrap();
    assert_eq!(
        s.backup_item("alpha", &g, ItemKind::Mail, "mail").unwrap(),
        a
    );
    assert_ne!(
        s.backup_item("alpha", &g, ItemKind::Files, "mail").unwrap(),
        a
    );
    assert_ne!(
        s.backup_item("alpha", &g, ItemKind::Mail, "other").unwrap(),
        a
    );
    let item = s.get_backup_item(&a).unwrap().unwrap();
    assert_eq!(
        (item.project_id.as_str(), item.tenant_id.as_deref()),
        ("alpha", Some("t"))
    );
    assert_eq!(item.retired_unix, None);

    assert!(
        s.backup_item("alpha", "not-its-generation", ItemKind::Mail, "x")
            .is_err()
    );
    assert!(s.backup_item("nobody", &g, ItemKind::Mail, "x").is_err());
    assert!(s.get_backup_item(&ItemId::random()).unwrap().is_none());
}

#[test]
fn a_delete_retires_every_item_in_the_same_transaction() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    project(&s, "beta", "t");
    let g = generation(&s, "alpha");
    let a = s.backup_item("alpha", &g, ItemKind::Mail, "mail").unwrap();
    let b = s.backup_item("alpha", &g, ItemKind::Mail, "other").unwrap();
    let other = s
        .backup_item("beta", &generation(&s, "beta"), ItemKind::Mail, "mail")
        .unwrap();
    assert!(s.pending_retire_notes().unwrap().is_empty());

    s.tombstone_project("alpha").unwrap().unwrap();
    let mut pending = s.pending_retire_notes().unwrap();
    pending.sort();
    let mut want = vec![a, b];
    want.sort();
    assert_eq!(pending, want);
    assert!(
        s.get_backup_item(&a)
            .unwrap()
            .unwrap()
            .retired_unix
            .is_some()
    );
    assert!(
        s.get_backup_item(&other)
            .unwrap()
            .unwrap()
            .retired_unix
            .is_none()
    );
    // No item for the deleted incarnation, before or after the slug is free again.
    assert!(s.backup_item("alpha", &g, ItemKind::Mail, "mail").is_err());
    s.clear_project_tombstone("alpha").unwrap();
    project(&s, "alpha", "t");
    let fresh = s
        .backup_item("alpha", &generation(&s, "alpha"), ItemKind::Mail, "mail")
        .unwrap();
    assert_ne!(fresh, a);
    // The catalogue outlives the delete: old items are still listed.
    assert_eq!(s.list_backup_items("alpha").unwrap().len(), 3);
}

#[test]
fn the_plain_row_delete_retires_too() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let a = s
        .backup_item("alpha", &generation(&s, "alpha"), ItemKind::Mail, "mail")
        .unwrap();
    assert!(s.delete_project("alpha").unwrap());
    assert_eq!(s.pending_retire_notes().unwrap(), vec![a]);
    assert!(!s.delete_project("alpha").unwrap());
}

#[test]
fn a_database_item_is_never_made_without_its_incarnation() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    assert!(
        s.backup_item("alpha", &g, ItemKind::Database, "managed-db")
            .is_err()
    );
    assert!(s.list_backup_items("alpha").unwrap().is_empty());
}

#[test]
fn a_sent_note_leaves_the_queue_and_only_retired_items_take_one() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let a = s.backup_item("alpha", &g, ItemKind::Mail, "mail").unwrap();
    assert!(s.record_retire_note_sent(&a, sent("t/1")).is_err());
    assert!(
        s.record_retire_note_sent(&ItemId::random(), sent("t/1"))
            .is_err()
    );
    s.tombstone_project("alpha").unwrap().unwrap();
    s.record_retire_note_sent(&a, sent("t/1")).unwrap();
    assert!(s.pending_retire_notes().unwrap().is_empty());
    assert_eq!(
        s.get_backup_item(&a).unwrap().unwrap().retire_note,
        Some(sent("t/1"))
    );
    // Sent again after a crash between upload and this row: harmless.
    s.record_retire_note_sent(&a, sent("t/2")).unwrap();
}

#[test]
fn copies_are_recorded_in_taken_order() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let a = s
        .backup_item("alpha", &generation(&s, "alpha"), ItemKind::Mail, "mail")
        .unwrap();
    assert!(s.list_backup_copies(&a).unwrap().is_empty());
    s.record_backup_copy(&a, sent("r/b"), 20).unwrap();
    s.record_backup_copy(&a, sent("r/a"), 10).unwrap();
    s.record_backup_copy(&a, sent("r/a"), 10).unwrap();
    let names: Vec<_> = s
        .list_backup_copies(&a)
        .unwrap()
        .into_iter()
        .map(|c| (c.taken_unix, c.record.name))
        .collect();
    assert_eq!(names, [(10, "r/a".to_string()), (20, "r/b".to_string())]);
    assert!(
        s.record_backup_copy(&ItemId::random(), sent("r/c"), 1)
            .is_err()
    );
}

/// The latest copy is the one taken last, of any schedule or of the one asked for; another
/// item's copies never answer.
#[test]
fn the_latest_copy_is_by_taken_time_and_schedule() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let files = s
        .backup_item("alpha", &g, ItemKind::Files, "files")
        .unwrap();
    let other = s.backup_item("alpha", &g, ItemKind::Mail, "mail").unwrap();
    assert!(s.latest_backup_copy(&files, None, 40).unwrap().is_none());
    s.record_backup_copy(&other, sent("r/m"), 99).unwrap();
    s.record_files_copy(&files, sent("r/n1"), 10, 1, CopySchedule::Nightly, None)
        .unwrap();
    s.record_files_copy(&files, sent("r/n2"), 30, 3, CopySchedule::Nightly, None)
        .unwrap();
    s.record_files_copy(&files, sent("r/h"), 40, 4, CopySchedule::Hourly, None)
        .unwrap();
    s.record_files_copy(&files, sent("r/h0"), 20, 2, CopySchedule::Hourly, None)
        .unwrap();
    let name = |sch| {
        s.latest_backup_copy(&files, sch, 40)
            .unwrap()
            .map(|c| c.record.name)
    };
    assert_eq!(name(None).as_deref(), Some("r/h"));
    assert_eq!(name(Some(CopySchedule::Nightly)).as_deref(), Some("r/n2"));
    assert_eq!(name(Some(CopySchedule::Hourly)).as_deref(), Some("r/h"));
}

#[test]
fn copies_per_day_are_bounded_per_item_and_per_tenant() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let a = s
        .backup_item("alpha", &generation(&s, "alpha"), ItemKind::Mail, "mail")
        .unwrap();
    assert!(s.may_send_backup_copy(&a, 2).unwrap());
    s.record_backup_copy(&a, sent("r/1"), now()).unwrap();
    assert!(s.may_send_backup_copy(&a, 2).unwrap());
    s.record_backup_copy(&a, sent("r/2"), now()).unwrap();
    assert!(!s.may_send_backup_copy(&a, 2).unwrap(), "two a day");
    project(&s, "beta", "u");
    let b = s
        .backup_item("beta", &generation(&s, "beta"), ItemKind::Mail, "mail")
        .unwrap();
    // The cap counts copies by when they were SENT: a copy of two-day-old data sent just now
    // uses today's allowance.
    s.record_backup_copy(&b, sent("r/old"), now() - 2 * 24 * 3600)
        .unwrap();
    assert!(!s.may_send_backup_copy(&b, 1).unwrap());
    assert!(s.may_send_backup_copy(&b, 2).unwrap());
    // ...and one sent two days ago doesn't count, whatever it holds.
    project(&s, "gamma", "v");
    let c = s
        .backup_item("gamma", &generation(&s, "gamma"), ItemKind::Mail, "mail")
        .unwrap();
    let txn = s.db.begin_write().unwrap();
    let old = format!("{c}:{:020}:r/x", now() - 2 * 24 * 3600);
    txn.open_table(BACKUP_COPIES_SENT)
        .unwrap()
        .insert(old.as_str(), &[][..])
        .unwrap();
    txn.commit().unwrap();
    assert!(s.may_send_backup_copy(&c, 1).unwrap());

    // Deleting and recreating the project buys the tenant nothing.
    s.tombstone_project("alpha").unwrap();
    assert!(
        !s.may_send_backup_copy(&a, 2).unwrap(),
        "a retired item gets no copy"
    );
    s.clear_project_tombstone("alpha").unwrap();
    project(&s, "alpha", "t");
    let again = s
        .backup_item("alpha", &generation(&s, "alpha"), ItemKind::Mail, "mail")
        .unwrap();
    assert!(!s.may_send_backup_copy(&again, 2).unwrap());
    assert!(!s.may_send_backup_copy(&ItemId::random(), 2).unwrap());
}

#[test]
fn the_control_store_clock_round_trips() {
    let (s, _d) = store();
    assert_eq!(s.control_store_sent_unix().unwrap(), None);
    s.record_control_store_sent(5, "v1").unwrap();
    s.record_control_store_sent(6, "v1").unwrap();
    assert_eq!(s.control_store_sent_unix().unwrap(), Some(6));
}

#[test]
fn the_confirmed_index_seq_only_rises_and_goes_with_the_project() {
    let (s, _d) = store();
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), None);
    assert_eq!(s.record_index_backup_confirmed("alpha", 0).unwrap(), 0);
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), Some(0));
    assert_eq!(s.record_index_backup_confirmed("alpha", 9).unwrap(), 9);
    assert_eq!(
        s.record_index_backup_confirmed("alpha", 3).unwrap(),
        9,
        "never backwards"
    );
    assert_eq!(s.record_index_backup_confirmed("alpha", 9).unwrap(), 9);
    assert_eq!(
        s.record_index_backup_confirmed("alpha", u64::MAX).unwrap(),
        u64::MAX
    );
    assert_eq!(s.confirmed_index_seq("beta").unwrap(), None);
    s.delete_index_backup_confirmed("alpha").unwrap();
    s.delete_index_backup_confirmed("alpha").unwrap();
    assert_eq!(s.confirmed_index_seq("alpha").unwrap(), None);
}

#[test]
fn the_opt_in_is_set_on_the_stored_row_and_only_there() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    assert!(!s.get_project("alpha").unwrap().unwrap().offsite_backup);
    assert!(s.set_project_offsite_backup("alpha", true).unwrap());
    assert!(s.get_project("alpha").unwrap().unwrap().offsite_backup);
    assert!(s.set_project_offsite_backup("alpha", false).unwrap());
    assert!(!s.get_project("alpha").unwrap().unwrap().offsite_backup);
    assert!(!s.set_project_offsite_backup("nobody", true).unwrap());

    // Store-owned: a whole-row write from a copy read before the admin's change keeps it...
    let stale = s.get_project("alpha").unwrap().unwrap();
    s.set_project_offsite_backup("alpha", true).unwrap();
    s.update_project(&stale).unwrap();
    assert!(s.get_project("alpha").unwrap().unwrap().offsite_backup);
    // ...nor can a copy turn it on, and a new row starts off whatever it says.
    let mut forged = s.get_project("alpha").unwrap().unwrap();
    s.set_project_offsite_backup("alpha", false).unwrap();
    forged.offsite_backup = true;
    s.update_project(&forged).unwrap();
    assert!(!s.get_project("alpha").unwrap().unwrap().offsite_backup);
    forged.id = "gamma".into();
    s.create_project(&forged).unwrap();
    assert!(!s.get_project("gamma").unwrap().unwrap().offsite_backup);
    // A row from before the field reads back opted out.
    let legacy: Project = serde_json::from_str(
        r#"{"id":"x","name":"x","tenant_id":null,"current_version":null,"vm_ip":null}"#,
    )
    .unwrap();
    assert!(!legacy.offsite_backup);
}

/// An item only noted as due is unknown off-host: a delete removes it and queues no note. Once a
/// copy starts it is the same item, since the same time, and is retired like any other, though
/// no copy of it was ever recorded: one may have been sent.
#[test]
fn an_item_only_noted_needs_no_retire_note() {
    let (s, _d) = store();
    let note = |g: &str| s.note_backup_item("alpha", g, ItemKind::Files, "files");
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let a = note(&g).unwrap();
    assert_eq!(note(&g).unwrap(), a);
    let row = s.get_backup_item(&a).unwrap().unwrap();
    assert!(row.noted);
    assert!(
        s.record_files_copy(&a, sent("r/a"), 1, 1, CopySchedule::Nightly, None)
            .is_err(),
        "its copy never started"
    );
    s.tombstone_project("alpha").unwrap().unwrap();
    assert!(s.pending_retire_notes().unwrap().is_empty());
    assert!(s.list_backup_items("alpha").unwrap().is_empty());
    assert_eq!(s.get_backup_item(&a).unwrap(), None);
    assert!(note(&g).is_err(), "its project is gone");

    assert!(s.clear_project_tombstone("alpha").unwrap());
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let b = note(&g).unwrap();
    let noted = s.get_backup_item(&b).unwrap().unwrap();
    let full = s.backup_item("alpha", &g, ItemKind::Files, "files");
    assert_eq!(full.unwrap(), b);
    assert_eq!(note(&g).unwrap(), b);
    let want = BackupItem {
        noted: false,
        ..noted
    };
    assert_eq!(s.get_backup_item(&b).unwrap(), Some(want));
    s.tombstone_project("alpha").unwrap().unwrap();
    assert_eq!(s.pending_retire_notes().unwrap(), vec![b]);
}

/// Copies dropped for want of time add up, with the project's files as of the last, until a
/// nightly one is finished: an hourly one is no nightly. A retired item's, or one's that is gone,
/// are nobody's to note.
#[test]
fn copies_out_of_time_count_until_a_nightly_is_finished() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let a = s
        .backup_item("alpha", &g, ItemKind::Files, "files")
        .unwrap();
    let noted = || {
        let item = s.get_backup_item(&a).unwrap().unwrap();
        item.out_of_time.map(|o| (o.copies, o.files))
    };
    let finish = |name, schedule| {
        s.record_files_copy(&a, sent(name), now(), 1, schedule, None)
            .unwrap()
    };
    assert_eq!(noted(), None);
    for (files, want) in [(7, (1, 7)), (9, (2, 9))] {
        s.note_copy_out_of_time(&a, files).unwrap();
        assert_eq!(noted(), Some(want));
    }
    finish("r/h", CopySchedule::Hourly);
    assert_eq!(noted(), Some((2, 9)));
    finish("r/n", CopySchedule::Nightly);
    assert_eq!(noted(), None);

    s.tombstone_project("alpha").unwrap().unwrap();
    s.note_copy_out_of_time(&a, 9).unwrap();
    assert_eq!(noted(), None);
    s.note_copy_out_of_time(&ItemId::random(), 9).unwrap();
}

/// Rows written while the clock was ahead, once it is right: they are no item's latest copy,
/// whatever came before or after them is, and they use up no allowance. A little ahead is only
/// a clock being corrected.
#[test]
fn copies_dated_in_the_future_neither_count_nor_come_last() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let a = s
        .backup_item("alpha", &generation(&s, "alpha"), ItemKind::Mail, "mail")
        .unwrap();
    let ahead = now() + 30 * DAY;
    let latest = || {
        let c = s.latest_backup_copy(&a, None, now()).unwrap();
        c.map(|c| c.record.name)
    };
    s.record_backup_copy(&a, sent("r/ahead"), ahead).unwrap();
    assert_eq!(latest(), None);
    s.record_backup_copy(&a, sent("r/now"), now()).unwrap();
    assert_eq!(latest().as_deref(), Some("r/now"));
    s.record_backup_copy(&a, sent("r/slack"), now() + 60)
        .unwrap();
    assert_eq!(latest().as_deref(), Some("r/slack"));
    let then = s.latest_backup_copy(&a, None, ahead).unwrap();
    assert_eq!(then.unwrap().record.name, "r/ahead", "its day came");

    project(&s, "beta", "u");
    let b = s
        .backup_item("beta", &generation(&s, "beta"), ItemKind::Mail, "mail")
        .unwrap();
    let send_at = |unix: u64, name: &str| {
        let txn = s.db.begin_write().unwrap();
        let key = format!("{b}:{unix:020}:{name}");
        txn.open_table(BACKUP_COPIES_SENT)
            .unwrap()
            .insert(key.as_str(), &[][..])
            .unwrap();
        txn.commit().unwrap();
    };
    send_at(ahead, "r/1");
    send_at(ahead + 1, "r/2");
    assert!(s.may_send_backup_copy(&b, 1).unwrap());
    send_at(now() + 60, "r/3");
    assert!(!s.may_send_backup_copy(&b, 1).unwrap());
}

/// Only `db_backup_item` makes a database's item, against its incarnation: one merely noted
/// would be handed out as a live one later.
#[test]
fn a_database_item_is_not_noted_without_its_incarnation() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let noted = s.note_backup_item("alpha", &g, ItemKind::Database, "db");
    assert!(noted.unwrap_err().to_string().contains("db_backup_item"));
    assert!(s.list_backup_items("alpha").unwrap().is_empty());
}

/// The last good copy is the newest of its schedule not found bad, checked or not.
#[test]
fn a_copy_found_bad_is_not_the_last_good_one() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let item = s
        .backup_item("alpha", &g, ItemKind::Files, "files")
        .unwrap();
    let good = || {
        s.good_backup_copy(&item, CopySchedule::Nightly, now())
            .unwrap()
            .map(|c| c.record.name)
    };
    assert_eq!(good(), None);
    for (name, age, schedule) in [
        ("r/1", 3 * DAY, CopySchedule::Nightly),
        ("r/2", 2 * DAY, CopySchedule::Nightly),
        ("r/h", DAY, CopySchedule::Hourly),
    ] {
        s.record_files_copy(&item, sent(name), now() - age, 1, schedule, None)
            .unwrap();
    }
    assert_eq!(good().as_deref(), Some("r/2"));
    s.record_copy_verdict("r/2", "v", false, now()).unwrap();
    assert_eq!(good().as_deref(), Some("r/1"));
    s.record_copy_verdict("r/1", "v", true, now()).unwrap();
    assert_eq!(good().as_deref(), Some("r/1"));
}

/// An hourly copy goes when its bucket's lock ends, though its row stays; a nightly one is kept.
#[test]
fn a_copy_no_longer_kept_is_not_the_last_good_one() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let item = s
        .backup_item("alpha", &g, ItemKind::Files, "files")
        .unwrap();
    for (name, schedule) in [
        ("r/n", CopySchedule::Nightly),
        ("r/h", CopySchedule::Hourly),
    ] {
        s.record_files_copy(&item, sent(name), now(), 1, schedule, None)
            .unwrap();
    }
    let copy = |schedule| s.good_backup_copy(&item, schedule, now()).unwrap();
    let hourly = copy(CopySchedule::Hourly).unwrap();
    let end = hourly.sent_unix + 2 * DAY;
    let kept = |schedule, at| s.good_backup_copy(&item, schedule, at).unwrap().is_some();
    assert!(kept(CopySchedule::Hourly, end - 1) && !kept(CopySchedule::Hourly, end));
    assert!(kept(CopySchedule::Nightly, end + 90 * DAY));
}

/// The items a project has now, by what they are of.
fn live(s: &Store, id: &str) -> Vec<String> {
    let p = s.get_project(id).unwrap().unwrap();
    let items = s.live_backup_items(&p).unwrap();
    items.into_iter().map(|(_, i)| i.what).collect()
}

/// A dropped database's item is of the project as it is now, and still not one of its things.
#[test]
fn a_dropped_databases_item_is_not_live() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    s.set_deployed_tier("alpha", "shared").unwrap();
    let db = s.db_incarnation("alpha").unwrap().unwrap();
    let g = generation(&s, "alpha");
    s.db_backup_item("alpha", &g, &db.incarnation).unwrap();
    assert_eq!(live(&s, "alpha"), [db_item_what(&db.incarnation)]);
    assert_eq!(s.record_db_dropped("alpha").unwrap(), 1);
    let (_, row) = &s.list_backup_items("alpha").unwrap()[0];
    assert_eq!(row.project_generation, g);
    assert!(live(&s, "alpha").is_empty());
}

/// P0-CAT-1: an item another incarnation left unretired, another tenant's perhaps, isn't the
/// project's of the same name.
#[test]
fn an_unretired_item_of_another_incarnation_is_not_live() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let id = s
        .backup_item("alpha", &g, ItemKind::Files, "files")
        .unwrap();
    assert_eq!(live(&s, "alpha"), ["files"]);
    let mut row = s.get_backup_item(&id).unwrap().unwrap();
    row.project_generation = "an-earlier-one".into();
    let txn = s.db.begin_write().unwrap();
    txn.open_table(BACKUP_ITEMS)
        .unwrap()
        .insert(
            id.to_string().as_str(),
            serde_json::to_vec(&row).unwrap().as_slice(),
        )
        .unwrap();
    txn.commit().unwrap();
    assert_eq!(
        s.list_backup_items("alpha").unwrap()[0].1.retired_unix,
        None
    );
    assert!(live(&s, "alpha").is_empty());
}
