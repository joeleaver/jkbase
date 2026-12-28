use super::*;
use crate::testutil::{entry, sealed};

fn main_file(dir: &std::path::Path) -> FileRef {
    sealed(dir, b"index", Encoding::Zstd).1
}

fn files_copy(files: Vec<FileRef>, schedule: CopySchedule) -> CopyRecord {
    CopyRecord::new_files(ItemId::random(), 41, schedule, 1_800_000_000, files)
}

#[test]
fn a_files_copy_round_trips_with_its_seq_and_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let list = entry(dir.path(), b"list", FileRole::PartList);
    let part = entry(dir.path(), b"segment", FileRole::Part);
    let keeper = Identity::generate();
    for schedule in [CopySchedule::Nightly, CopySchedule::Hourly] {
        let r = files_copy(
            vec![main_file(dir.path()), list.clone(), part.clone()],
            schedule,
        );
        let env = seal_record(&[&keeper.to_public()], &r).unwrap();
        let back = open_record(&keeper, &env).unwrap();
        assert_eq!(back.kind, ItemKind::Files);
        assert_eq!(back.index_seq, Some(41));
        assert_eq!(back.schedule, schedule);
        assert_eq!(back.files[1].role, FileRole::PartList);
    }
    // Only files' copies name lists or parts.
    let mut mail = CopyRecord::new(
        ItemId::random(),
        ItemKind::Mail,
        1,
        vec![main_file(dir.path()), list],
    );
    assert!(mail.validate().is_err());
    mail.files[1] = part;
    assert!(mail.validate().is_err());
    mail.files.pop();
    mail.validate().unwrap();
}

/// A record of any other kind is exactly what it was before index seqs and schedules, so an
/// older reader (refusing unknown fields) still takes it; and an older record reads as
/// nightly, with no seq.
#[test]
fn other_kinds_read_and_write_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let db = CopyRecord::new(
        ItemId::random(),
        ItemKind::Database,
        1,
        vec![main_file(dir.path())],
    );
    let v = serde_json::to_value(&db).unwrap();
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys.len(), 5, "{keys:?}");
    assert!(v.get("index_seq").is_none() && v.get("schedule").is_none());
    let back: CopyRecord = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(
        (back.index_seq, back.schedule),
        (None, CopySchedule::Nightly)
    );

    let files = files_copy(vec![main_file(dir.path())], CopySchedule::Nightly);
    let v = serde_json::to_value(&files).unwrap();
    assert_eq!(v["index_seq"], 41);
    assert!(v.get("schedule").is_none());
    let hourly = files_copy(vec![main_file(dir.path())], CopySchedule::Hourly);
    assert_eq!(serde_json::to_value(&hourly).unwrap()["schedule"], "hourly");
    let nightly: CopySchedule = serde_json::from_value("nightly".into()).unwrap();
    assert_eq!(nightly, CopySchedule::Nightly);

    // Whose it is, by a hash: the same for all a tenant has, and not its id.
    let owner = OwnerId::of("tenant");
    assert!(owner == OwnerId::of("tenant") && owner != OwnerId::of("tenant2"));
    let owned = serde_json::to_value(db.owned_by(Some(owner))).unwrap();
    assert_eq!(owned["owner"].as_str().map(str::len), Some(32));
    let back: CopyRecord = serde_json::from_value(owned).unwrap();
    assert_eq!(back.owner, Some(owner));

    // An unknown schedule is refused, not defaulted.
    let mut odd = serde_json::to_value(&hourly).unwrap();
    odd["schedule"] = "weekly".into();
    assert!(serde_json::from_value::<CopyRecord>(odd).is_err());
}

#[test]
fn seqs_schedules_and_part_lists_only_where_they_belong() {
    let dir = tempfile::tempdir().unwrap();
    let main = main_file(dir.path());
    let list = entry(dir.path(), b"list", FileRole::PartList);
    let part = entry(dir.path(), b"segment", FileRole::Part);
    let mut cases: Vec<(&str, CopyRecord)> = Vec::new();

    let mut no_seq = files_copy(vec![main.clone()], CopySchedule::Nightly);
    no_seq.index_seq = None;
    cases.push(("files copy without a seq", no_seq));
    cases.push((
        "files copy with no main",
        files_copy(vec![list.clone()], CopySchedule::Nightly),
    ));
    let mut second_main = main_file(dir.path());
    second_main.id = ObjectId::random();
    cases.push((
        "files copy with two mains",
        files_copy(vec![main.clone(), second_main], CopySchedule::Nightly),
    ));
    for kind in [ItemKind::Database, ItemKind::Mail, ItemKind::Disk] {
        let mut seq = CopyRecord::new(ItemId::random(), kind, 1, vec![main.clone()]);
        seq.index_seq = Some(1);
        cases.push(("a seq on another kind", seq));
        let mut hourly = CopyRecord::new(ItemId::random(), kind, 1, vec![main.clone()]);
        hourly.schedule = CopySchedule::Hourly;
        cases.push(("hourly on another kind", hourly));
    }
    for kind in [ItemKind::Database, ItemKind::Disk] {
        for extra in [&list, &part] {
            let r = CopyRecord::new(ItemId::random(), kind, 1, vec![main.clone(), extra.clone()]);
            cases.push(("parts on a single-file kind", r));
        }
    }
    let keeper = Identity::generate();
    for (what, r) in cases {
        assert!(r.validate().is_err(), "{what} accepted");
        assert!(
            seal_record(&[&keeper.to_public()], &r).is_err(),
            "{what} sealed"
        );
        let raw = envelope::seal(&[&keeper.to_public()], &serde_json::to_vec(&r).unwrap()).unwrap();
        assert!(open_record(&keeper, &raw).is_err(), "{what} opened");
    }
}

/// A record exactly as the format wrote it before index seqs and schedules (a literal, not a
/// round trip of today's type) still reads: nightly, no seq.
#[test]
fn an_old_record_reads_as_nightly_without_a_seq() {
    let sha = "ab".repeat(32);
    let old = format!(
        r#"{{"format":1,"item":"{item}","kind":"database","taken_unix":1800000000,
        "files":[{{"id":"{id}","version_id":"v1","role":"main","sealed_size":{sealed},
        "sealed_sha256":"{sha}","inner_size":1000,"encoding":"none","data_size":1000,
        "data_sha256":"{sha}","key":"{key}="}}]}}"#,
        item = "11".repeat(16),
        id = "22".repeat(16),
        key = "M".repeat(43),
        sealed = jkbase_seal::sealed_len(1000).unwrap(),
    );
    let r: CopyRecord = serde_json::from_str(&old).unwrap();
    assert_eq!((r.index_seq, r.schedule), (None, CopySchedule::Nightly));
    assert_eq!(r.kind, ItemKind::Database);
    r.validate().unwrap();
}
