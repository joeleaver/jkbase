use super::*;
use jkbase_backup::report::{CopyName, Deletion, FileIds, KeeperReport, Verdict, Versions};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_seal::ObjectId;

const DAY: u64 = 86_400;

struct Bench {
    s: Store,
    _d: tempfile::TempDir,
    item: ItemId,
    now: u64,
}

fn now_unix() -> u64 {
    auth::timestamp_ms() / 1000
}

fn bench() -> Bench {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(&d.path().join("c.redb")).unwrap();
    project(&s, "alpha", "t");
    let g = s.project_generation("alpha").unwrap().unwrap();
    let item = s
        .backup_item("alpha", &g, ItemKind::Files, "files")
        .unwrap();
    Bench {
        s,
        _d: d,
        item,
        now: now_unix(),
    }
}

fn copy_name(record: &str) -> CopyName {
    CopyName {
        record: record.into(),
        version_id: "v1".into(),
    }
}

fn verdict(record: &str, good: bool, checked_unix: u64) -> Verdict {
    Verdict {
        copy: copy_name(record),
        good,
        checked_unix,
        why: None,
        newest_may_be_missing: false,
        whole_store: false,
    }
}

fn report(run_unix: u64) -> KeeperReport {
    KeeperReport {
        format: KeeperReport::FORMAT,
        seq: 1,
        bucket: "b".into(),
        run_unix,
        deletion: Deletion::On,
        verdicts: vec![],
        gone: FileIds::default(),
        gone_copies: vec![],
        gone_hourly: FileIds::default(),
        gone_others: vec![],
        deleting: Versions::default(),
        listed: None,
        kept: None,
        alerts: vec![],
        large_deletion: None,
    }
}

impl Bench {
    /// A copy sent now; its main file's id.
    fn copy(&self, record: &str, taken: u64, schedule: CopySchedule) -> ObjectId {
        let id = ObjectId::random();
        self.with_main(record, taken, schedule, &id.to_hex());
        id
    }

    fn with_main(&self, record: &str, taken: u64, schedule: CopySchedule, file_id: &str) {
        let main = CopyFile {
            file_id: file_id.into(),
            version_id: "v1".into(),
            sealed_size: 1,
            sealed_sha256: "00".into(),
            inner_size: 1,
            encoding: "identity".into(),
            data_size: 1,
            data_sha256: "00".into(),
        };
        let sent = SentObject {
            name: record.into(),
            version_id: "v1".into(),
        };
        self.s
            .record_files_copy(&self.item, sent, taken, 42, schedule, Some(main))
            .unwrap();
    }

    fn absent(&self, record: &str) -> Option<Absence> {
        let all = self.s.list_backup_copies(&self.item).unwrap();
        let c = all.into_iter().find(|c| c.record.name == record).unwrap();
        c.absent.map(|a| a.why)
    }

    fn take(&self, r: &KeeperReport) -> usize {
        self.s.record_copies_there(r).unwrap()
    }

    fn good(&self) -> Option<String> {
        let nightly = CopySchedule::Nightly;
        let c = self.s.good_backup_copy(&self.item, nightly, self.now);
        c.unwrap().map(|c| c.record.name)
    }
}

/// Announced, it may be gone; gone, it is; seen since, it is there. Each only for that very
/// version, and the same report again changes nothing.
#[test]
fn a_copy_is_in_doubt_then_gone_and_back_if_seen() {
    let b = bench();
    for (record, taken) in [("r/a", 10), ("r/b", 20)] {
        b.copy(record, taken, CopySchedule::Nightly);
    }
    assert_eq!(b.take(&report(b.now)), 0);
    let mut other = report(b.now);
    other.gone_copies = vec![CopyName {
        version_id: "v2".into(),
        ..copy_name("r/b")
    }];
    assert_eq!(b.take(&other), 0);

    let mut first = report(b.now);
    first.deleting.copies = vec![copy_name("r/b"), copy_name("r/unknown")];
    // It was still there then, which is no reason to count on it.
    first.verdicts = vec![verdict("r/b", true, b.now)];
    assert_eq!((b.take(&first), b.take(&first)), (1, 0));
    assert_eq!(b.absent("r/b"), Some(Absence::MayBeGone));
    assert_eq!(b.good().as_deref(), Some("r/a"));
    // A report that doesn't name it settles nothing.
    assert_eq!(b.take(&report(b.now + 1)), 0);

    let mut gone = report(b.now + 2);
    gone.gone_copies = vec![copy_name("r/b")];
    assert_eq!((b.take(&gone), b.take(&gone)), (1, 0));
    assert_eq!(b.absent("r/b"), Some(Absence::Gone));
    let all = b.s.list_backup_copies(&b.item).unwrap();
    assert_eq!(
        all[1].absent.unwrap().since_unix,
        b.now,
        "the first to say so"
    );
    assert_eq!(b.absent("r/a"), None);

    let mut seen = report(b.now + 3);
    seen.verdicts = vec![verdict("r/b", true, b.now)];
    assert_eq!(b.take(&seen), 1);
    assert_eq!(b.good().as_deref(), Some("r/b"));
}

/// The list of files shows also what no report we saw had told of. No list, or a copy sent since
/// the run began, or a row without a file's id, shows nothing.
#[test]
fn a_copy_whose_main_file_is_not_listed_does_not_count() {
    let b = bench();
    let id = b.copy("r/a", 10, CopySchedule::Nightly);
    b.with_main("r/odd", 5, CopySchedule::Nightly, "no id");
    b.copy("r/h", 11, CopySchedule::Hourly);
    let with = |run, listed: Option<Vec<ObjectId>>| {
        let mut r = report(run);
        r.listed = listed.map(FileIds::new);
        r
    };
    let later = b.now + DAY;
    assert_eq!(b.take(&with(later, None)), 0);
    assert_eq!(b.take(&with(b.now, Some(vec![]))), 0);
    assert_eq!(b.take(&with(later, Some(vec![id]))), 0);
    assert_eq!(b.take(&with(later, Some(vec![]))), 1);
    assert_eq!(b.absent("r/a"), Some(Absence::FileMissing));
    assert_eq!((b.absent("r/h"), b.absent("r/odd")), (None, None));

    // Its record being there, or no list, doesn't bring the file back. The list does.
    let mut r = with(later, None);
    r.verdicts = vec![verdict("r/a", true, later)];
    assert_eq!(b.take(&r), 0);
    assert_eq!(
        b.s.record_copy_verdict("r/a", "v1", true, later).unwrap(),
        VerdictOutcome::NotThere
    );
    assert_eq!(b.s.confirmed_index_seq("alpha").unwrap(), None);
    assert_eq!(b.take(&with(later, Some(vec![id]))), 1);
    assert_eq!(b.absent("r/a"), None);
    // Listed, but about to go.
    let mut r = with(later, Some(vec![id]));
    r.deleting.files = FileIds::new([id]);
    assert_eq!(b.take(&r), 1);
    assert_eq!(b.absent("r/a"), Some(Absence::FileMissing));
}

/// Files that went say it without a list, each bucket's of its own copies.
#[test]
fn a_main_file_that_went_is_missed_in_either_bucket() {
    let b = bench();
    let nightly = b.copy("r/n", 10, CopySchedule::Nightly);
    let hourly = b.copy("r/h", 11, CopySchedule::Hourly);
    let mut r = report(b.now);
    r.gone = FileIds::new([hourly]);
    r.gone_hourly = FileIds::new([nightly]);
    assert_eq!(b.take(&r), 0);
    r.gone = FileIds::new([nightly]);
    r.gone_hourly = FileIds::new([hourly]);
    assert_eq!(b.take(&r), 2);
}

/// A row nobody can read costs only itself.
#[test]
fn a_row_that_cannot_be_read_hides_no_other() {
    let b = bench();
    b.copy("r/a", 10, CopySchedule::Nightly);
    let txn = b.s.db.begin_write().unwrap();
    txn.open_table(BACKUP_COPIES)
        .unwrap()
        .insert("junk", &b"{"[..])
        .unwrap();
    txn.commit().unwrap();
    let mut r = report(b.now);
    r.gone_copies = vec![copy_name("r/a")];
    assert_eq!(b.take(&r), 1);
}

/// With its newest copy gone, an item is as late as the one before makes it; with all gone, as if
/// none had come since it was due, though not as if there never was one.
#[test]
fn a_copy_that_is_gone_makes_nothing_punctual() {
    let b = bench();
    let row = b.s.get_backup_item(&b.item).unwrap().unwrap();
    let age = |now| b.s.nightly_age(&b.item, &row, now).unwrap();
    assert_eq!(age(b.now).last_unix, None);
    b.copy("r/a", 10, CopySchedule::Nightly);
    let last = age(b.now).last_unix;
    assert!(last.is_some());
    let mut r = report(b.now);
    r.gone_copies = vec![copy_name("r/a")];
    b.take(&r);
    let all_gone = age(b.now + 3 * DAY);
    assert_eq!(all_gone.last_unix, Some(row.created_unix));
    assert!(all_gone.late);
}

/// The keeper looked again and thinks otherwise of the same check: its file went missing, then was
/// back. The later report counts, but not one with an older check.
#[test]
fn the_later_report_of_one_check_counts() {
    use VerdictOutcome::*;
    let b = bench();
    b.copy("r/a", 10, CopySchedule::Nightly);
    let say = |good, at| b.s.record_copy_verdict("r/a", "v1", good, at).unwrap();
    assert_eq!((say(true, 100), say(true, 100)), (Recorded, Superseded));
    assert_eq!((say(false, 100), say(false, 100)), (Recorded, Superseded));
    assert_eq!(b.good(), None);
    assert_eq!(say(true, 99), Superseded);
    assert_eq!(say(true, 100), Recorded);
    assert_eq!(b.good().as_deref(), Some("r/a"));
}

/// A database's newest copy gone asks for one new backup, from when that was first said.
#[test]
fn a_databases_newest_copy_gone_is_told() {
    let b = bench();
    b.s.set_deployed_tier("alpha", "colocated").unwrap();
    let p = b.s.get_project("alpha").unwrap().unwrap();
    let db = b.s.db_incarnation("alpha").unwrap().unwrap();
    let item =
        b.s.db_backup_item("alpha", &db.project_generation, &db.incarnation)
            .unwrap();
    let sent = |name: &str| SentObject {
        name: name.into(),
        version_id: "v1".into(),
    };
    b.s.record_backup_copy(&item, sent("r/1"), 10).unwrap();
    let mut r = report(b.now);
    r.deleting.copies = vec![copy_name("r/1")];
    b.take(&r);
    let mut r = report(b.now + 60);
    r.gone_copies = vec![copy_name("r/1")];
    b.take(&r);
    assert_eq!(b.s.db_copy_found_bad(&p, b.now).unwrap(), Some(b.now));
    b.s.record_backup_copy(&item, sent("r/2"), 20).unwrap();
    assert_eq!(b.s.db_copy_found_bad(&p, b.now).unwrap(), None);
}

/// With more files than a report can list, a check that found the copy good after its file was last
/// missed shows that it is back; an older check doesn't.
#[test]
fn a_later_check_brings_a_missing_file_back_without_a_list() {
    let b = bench();
    let id = b.copy("r/a", 10, CopySchedule::Nightly);
    let good = |run, checked| {
        let mut r = report(run);
        r.verdicts = vec![verdict("r/a", true, checked)];
        r
    };
    let mut r = good(b.now, b.now);
    r.gone = FileIds::new([id]);
    b.take(&r);
    r.run_unix = b.now + 2 * DAY;
    b.take(&r);
    b.take(&good(b.now + 3 * DAY, b.now + DAY));
    assert_eq!(b.absent("r/a"), Some(Absence::FileMissing));
    b.take(&good(b.now + 3 * DAY, b.now + 3 * DAY));
    assert_eq!(b.absent("r/a"), None);
}

/// Of a name used again only an earlier version went, and is told in words: the file is there.
#[test]
fn an_earlier_version_that_went_is_not_the_copy() {
    let b = bench();
    let id = b.copy("r/a", 10, CopySchedule::Nightly);
    let earlier = vec![format!("o/{}: an earlier version", id.to_hex())];
    let mut r = report(b.now + DAY);
    r.gone_others = earlier.clone();
    assert_eq!(b.take(&r), 0);
    // It was in doubt while only the id was told.
    r.gone_others = vec![];
    r.deleting.files = FileIds::new([id]);
    b.take(&r);
    assert_eq!(b.absent("r/a"), Some(Absence::FileMissing));
    let mut r = report(b.now + 2 * DAY);
    r.gone_others = earlier;
    r.listed = Some(FileIds::new([id]));
    b.take(&r);
    assert_eq!(b.absent("r/a"), None);
}

/// One that only may be gone still counts as sent: a false "no new copy" would come with every
/// deletion the keeper announces.
#[test]
fn a_copy_that_may_be_gone_is_still_punctual() {
    let b = bench();
    let created = b.now - 5 * DAY;
    let mut row = b.s.get_backup_item(&b.item).unwrap().unwrap();
    row.created_unix = created;
    b.copy("r/a", 10, CopySchedule::Nightly);
    let age = || b.s.nightly_age(&b.item, &row, b.now + 60).unwrap();
    let sent = age().last_unix;
    let mut r = report(b.now);
    r.deleting.copies = vec![copy_name("r/a")];
    b.take(&r);
    assert_eq!(b.absent("r/a"), Some(Absence::MayBeGone));
    assert_eq!((age().last_unix, age().late), (sent, false));
    r.gone_copies = std::mem::take(&mut r.deleting.copies);
    b.take(&r);
    assert_eq!((age().last_unix, age().late), (Some(created), true));
}

fn known_good(b: &Bench) -> bool {
    let good = b.s.newest_checked_copy(&b.item, true, b.now).unwrap();
    good.is_some()
}

/// Left out by reports that couldn't see everything, a good copy stays good for three days from the
/// first of them, each counted once; being seen starts that anew.
#[test]
fn a_good_copy_left_out_of_cut_listings_stays_good_for_three_days() {
    let b = bench();
    b.copy("r/a", 10, CopySchedule::Nightly);
    let good = |at| b.s.record_copy_verdict("r/a", "v1", true, at).unwrap();
    good(b.now);
    let cut = |day| b.take(&report(b.now + day * DAY));
    assert_eq!((cut(1), cut(1), cut(3)), (1, 0, 0));
    assert!(known_good(&b));
    let mut seen = report(b.now + 3 * DAY);
    seen.verdicts = vec![verdict("r/a", true, b.now)];
    assert_eq!(b.take(&seen), 1);
    assert_eq!((cut(4), cut(6)), (1, 0));
    assert!(known_good(&b));
    assert_eq!(cut(7), 1);
    assert!(!known_good(&b));
    assert_eq!(cut(8), 0);
}

/// A clock set back doesn't make the doubt last: three days either way end it.
#[test]
fn a_clock_set_back_ends_the_doubt_too() {
    let b = bench();
    b.copy("r/a", 10, CopySchedule::Nightly);
    b.s.record_copy_verdict("r/a", "v1", true, b.now).unwrap();
    b.take(&report(b.now + 9 * DAY));
    b.take(&report(b.now + 7 * DAY));
    assert!(known_good(&b));
    b.take(&report(b.now + 6 * DAY));
    assert!(!known_good(&b));
}

/// A whole report that leaves it out, and any that says it went or may have, ends it at once, in
/// doubt already or not.
#[test]
fn a_good_copy_really_missing_is_not_good_any_more() {
    for doubted in [false, true] {
        for how in ["whole", "gone", "deleting"] {
            let b = bench();
            b.copy("r/a", 10, CopySchedule::Nightly);
            b.s.record_copy_verdict("r/a", "v1", true, b.now).unwrap();
            if doubted {
                b.take(&report(b.now + 1));
            }
            assert!(known_good(&b));
            let mut r = report(b.now + 2);
            match how {
                "whole" => r.kept = Some(Default::default()),
                "gone" => r.gone_copies = vec![copy_name("r/a")],
                _ => r.deleting.copies = vec![copy_name("r/a")],
            }
            b.take(&r);
            let copy = b.s.list_backup_copies(&b.item).unwrap().remove(0);
            assert_eq!((copy.verdict, copy.doubt_unix), (None, None), "{how}");
        }
    }
}

/// Several copies name one file: what one of them says of that file holds for the last too, however
/// it was learned. That an older one is deleted when its time is over says nothing of the file.
#[test]
fn the_last_copy_is_fit_only_if_no_other_knows_its_file_to_be_bad() {
    type Learn = fn(&Bench, &str);
    let cases: [(&str, Learn, bool); 4] = [
        ("nothing", |_, _| {}, true),
        (
            "the older is gone",
            |b, _| {
                let mut r = report(b.now);
                r.gone_copies = vec![copy_name("r/1")];
                b.take(&r);
                assert_eq!(b.absent("r/1"), Some(Absence::Gone));
            },
            true,
        ),
        (
            "the older is bad",
            |b, _| {
                let bad = b.s.record_copy_verdict("r/1", "v1", false, b.now);
                bad.unwrap();
            },
            false,
        ),
        (
            "the file wasn't there for the older",
            |b, file| {
                let mut r = report(b.now);
                r.gone = FileIds::new([ObjectId::from_hex(file).unwrap()]);
                b.take(&r);
                assert_eq!(b.absent("r/1"), Some(Absence::FileMissing));
            },
            false,
        ),
    ];
    let nightly = CopySchedule::Nightly;
    for (what, learn, fit) in cases {
        let b = bench();
        let file = b.copy("r/1", 10, nightly).to_hex();
        learn(&b, &file);
        // Recorded since: nothing is known of this row itself.
        b.with_main("r/2", 20, nightly, &file);
        let last = || b.s.fit_disk_copy(&b.item, b.now).unwrap();
        assert_eq!(last().is_some(), fit, "{what}");
        b.copy("r/3", 30, nightly);
        assert!(last().is_some(), "{what}: another file");
    }
}
