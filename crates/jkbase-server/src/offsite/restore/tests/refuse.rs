//! What a restore refuses, leaving the live store as it was.

use super::*;
use jkbase_control::store::SentObject;
use jkbase_objectstore::RemoteCopy;

async fn copied(keys: &[&str], schedule: CopySchedule) -> (Down, BackupCopy) {
    let mut u = up().await;
    u.put_sent(keys).await;
    let copy = u.copy(schedule).await;
    u.put_sent(&["since"]).await;
    (u.stop(), copy)
}

fn main_name(copy: &BackupCopy) -> String {
    format!("{OBJECTS}{}", copy.main.as_ref().unwrap().file_id)
}

#[tokio::test]
async fn a_running_server_refuses_the_command_and_a_wrong_data_dir_gets_no_store() {
    let dir = tempfile::tempdir().unwrap();
    assert!(cli::open_control(dir.path()).is_err());
    assert!(!dir.path().join("jkbase.redb").exists());
    let server = Store::open(&dir.path().join("jkbase.redb")).unwrap();
    let e = cli::open_control(dir.path()).err().unwrap();
    assert!(format!("{e:#}").contains("still running"), "{e:#}");
    drop(server);
    cli::open_control(dir.path()).unwrap();
}

#[tokio::test]
async fn a_tampered_or_missing_index_is_refused_even_with_allow_missing() {
    for (n, harm) in [tamper, lose].into_iter().enumerate() {
        let (d, copy) = copied(&["a", "b"], CopySchedule::Nightly).await;
        harm(&d.s3, &main_name(&copy));
        for opener in [d.host(), d.recovery()] {
            let req = Request {
                allow_missing: true,
                ..request(&copy)
            };
            let e = d.refused(&opener, req).await;
            assert!(e.contains("the copy's index"), "{n}: {e}");
        }
    }
}

#[tokio::test]
async fn a_tampered_or_missing_part_is_refused_unless_told_to_go_on_without_it() {
    for harm in [tamper, lose] {
        let (d, copy) = copied(&["a", "b", "c"], CopySchedule::Nightly).await;
        harm(&d.s3, &d.part_name("b"));
        let before = contents(&d.live()).await;
        let e = d.run(&d.host(), request(&copy)).await.unwrap_err();
        let lost = e.downcast_ref::<PartsLost>().unwrap();
        let names: Vec<_> = lost.objects.iter().map(|o| o.key.as_str()).collect();
        assert_eq!(names, ["b"]);
        assert!(!d.marker().exists());
        assert_eq!(contents(&d.live()).await, before);
        let req = Request {
            allow_missing: true,
            ..request(&copy)
        };
        let Outcome::Restored(r) = d.run(&d.host(), req).await.unwrap() else {
            panic!("not restored");
        };
        assert_eq!((r.objects, r.left_out.len()), (2, 1));
        assert_eq!(r.left_out[0].key, "b");
        assert_eq!(keys(&contents(&d.live()).await), ["bkt/a", "bkt/c"]);
        d.assert_named_total().await;
    }
}

/// With the data key the lists aren't needed; without it, a lost list loses its parts.
#[tokio::test]
async fn a_tampered_or_missing_part_list_loses_its_parts_only() {
    for harm in [tamper, lose] {
        let (d, copy) = copied(&["a", "b", "c"], CopySchedule::Nightly).await;
        let lists = d.list_names(&d.s3, &copy).await;
        assert_eq!(lists.len(), 2);
        harm(&d.s3, &lists[0]);
        d.restored(&d.recovery(), &copy).await;
        d.recreate(TENANT);
        let e = d.run(&d.recovery(), request(&copy)).await.unwrap_err();
        let lost = e.downcast_ref::<PartsLost>().unwrap().objects.len();
        assert!(lost == 1 || lost == 2, "{lost}");
        let req = Request {
            allow_missing: true,
            ..request(&copy)
        };
        d.run(&d.recovery(), req).await.unwrap();
        assert_eq!(contents(&d.live()).await.len(), 3 - lost);
    }
}

/// A provider that won't answer has not said that a file is gone.
#[tokio::test]
async fn a_refused_read_is_no_lost_part() {
    let (d, copy) = copied(&["a"], CopySchedule::Nightly).await;
    let root = d.data.join("objectstore-restore/staging").join(PROJECT);
    d.s3.state().refuse_gets = true;
    let req = Request {
        allow_missing: true,
        ..request(&copy)
    };
    let e = d.refused(&d.host(), req).await;
    assert!(e.contains("fetching the copy's index"), "{e}");
    assert!(root.exists());
}

#[tokio::test]
async fn the_wrong_key_opens_nothing() {
    let (d, copy) = copied(&["a"], CopySchedule::Nightly).await;
    let e = d
        .refused(&Opener::Recovery(Identity::generate()), request(&copy))
        .await;
    assert!(e.contains("is this the recovery key?"), "{e}");
    d.refused(&Opener::Host(HostKey::generate()), request(&copy))
        .await;
}

#[tokio::test]
async fn a_deleted_projects_copy_needs_the_recovery_key_and_the_same_owner() {
    let (d, copy) = copied(&["a"], CopySchedule::Nightly).await;
    d.recreate(TENANT);
    let e = d.refused(&d.host(), request(&copy)).await;
    assert!(e.contains("only the recovery key"), "{e}");
    let (d, copy) = copied(&["a"], CopySchedule::Nightly).await;
    d.recreate("someone-else");
    let e = d.refused(&d.recovery(), request(&copy)).await;
    assert!(e.contains("another owner"), "{e}");
}

#[tokio::test]
async fn unknown_records_projects_and_path_like_ids_are_refused() {
    let (d, copy) = copied(&["a"], CopySchedule::Nightly).await;
    let ask = |project, record| Request {
        project,
        record,
        ..request(&copy)
    };
    let e = d.refused(&d.host(), ask(PROJECT, "r/none")).await;
    assert!(e.contains("no files copy"), "{e}");
    let e = d.refused(&d.host(), ask("other", &copy.record.name)).await;
    assert!(e.contains("no project other"), "{e}");
    for id in ["..", "../proj", "a/b", ""] {
        let e = d.refused(&d.host(), ask(id, &copy.record.name)).await;
        assert!(e.contains("is not a project id"), "{e}");
    }
    d.control.tombstone_project(PROJECT).unwrap();
    let e = d.refused(&d.host(), request(&copy)).await;
    assert!(e.contains("deletion hasn't finished"), "{e}");
}

/// The server deletes by these names later, so rows no mover writes refuse the index.
#[tokio::test]
async fn malformed_slow_copies_refuse_the_index() {
    let id = "00000000000000000000000000000001";
    for (target, object, ok) in [
        ("use", id, true),
        ("../use", id, false),
        ("use", "../../o/x", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let s = ObjectStore::open(dir.path()).unwrap();
        let c = RemoteCopy {
            target: target.into(),
            object_id: object.into(),
            version_id: "1".into(),
            sealed_len: 1,
        };
        s.add_remote_pending("abcd", 1, &[c]).await.unwrap();
        let r = slow::check(&s, None).await;
        assert_eq!(r.is_ok(), ok, "{target} {object}: {r:?}");
    }
}

/// Free space at exactly what is needed, and one byte short of it.
#[tokio::test]
async fn a_copy_the_disk_cant_hold_is_refused() {
    let (d, _copy) = copied(&["a"], CopySchedule::Nightly).await;
    let ix = BackupCopyReader::open(&ObjectStore::index_path(&d.live())).unwrap();
    let parts = ix.parts(None, usize::MAX).unwrap();
    assert_eq!(parts.len(), 2);
    let (data, sealed) = parts.iter().fold((0, 0), |(d, s), p| {
        (d + p.sent.data_size, s + p.sent.sealed_size)
    });
    let index = 10 << 20;
    let empty = tempfile::tempdir().unwrap();
    let at = |root: &Path| Staging {
        root: root.to_path_buf(),
        scratch: root.to_path_buf(),
    };
    // In the live root every part is already there: only refetching could need room.
    for (st, opened) in [(at(empty.path()), data), (at(&d.live()), 0)] {
        let need = opened + sealed + 2 * index + (1 << 30);
        fetch::check_space(&ix, &st, index, need).unwrap();
        let e = fetch::check_space(&ix, &st, index, need - 1).unwrap_err();
        assert!(e.to_string().contains("bytes free"), "{e:#}");
    }
}

/// Eight parts of up to 5 GiB are fetched at once, each on disk sealed and opened.
#[test]
fn the_disk_check_covers_the_parts_in_flight() {
    const GIB: u64 = 1 << 30;
    const PART: u64 = 5 * GIB;
    let sealed = jkbase_seal::sealed_len(PART).unwrap();
    let mut p = fetch::Peak::default();
    for _ in 0..3 {
        p.add(PART, sealed, 0);
    }
    assert_eq!(p.bytes(), 3 * (PART + sealed));
    for _ in 0..97 {
        p.add(PART, sealed, 0);
    }
    assert_eq!(p.bytes(), 100 * PART + 8 * sealed);
    // Small ones are never the worst eight, wherever they come.
    let mut mixed = fetch::Peak::default();
    for n in 0..100 {
        let size = if n % 10 == 0 { PART } else { GIB };
        mixed.add(size, size, 0);
    }
    assert_eq!(mixed.bytes(), 10 * PART + 90 * GIB + 8 * PART);
    // A rerun with 60 already staged, one of them cut short.
    let mut rerun = fetch::Peak::default();
    for n in 0..100 {
        let staged = match n {
            0 => GIB,
            1..60 => PART,
            _ => 0,
        };
        rerun.add(PART, sealed, staged);
    }
    assert_eq!(rerun.bytes(), 4 * GIB + 40 * PART + 8 * sealed);
    fetch::fits(p.bytes(), p.bytes() + GIB).unwrap();
    fetch::fits(p.bytes(), p.bytes() + GIB - 1).unwrap_err();
    // Sizes out of a copy can't wrap it round to little.
    p.add(u64::MAX, u64::MAX, 0);
    fetch::fits(p.bytes(), u64::MAX - 1).unwrap_err();
}

/// Only the provider saying it has no such file, or sending it whole and wrong, loses a part.
#[tokio::test]
async fn an_answer_that_says_nothing_of_the_part_is_no_lost_part() {
    let (d, copy) = copied(&["a", "b"], CopySchedule::Hourly).await;
    let allow = || Request {
        allow_missing: true,
        ..request(&copy)
    };
    let name = d.part_name("a");
    // More bytes than the part has, every time: an S3 protocol error.
    let more = |s3: &FakeS3| {
        s3.state()
            .only_version(&name)
            .data
            .as_mut()
            .unwrap()
            .push(0)
    };
    more(&d.s3);
    let e = d.refused(&d.host(), allow()).await;
    assert!(e.contains("fetching part"), "{e}");
    d.s3.state()
        .only_version(&name)
        .data
        .as_mut()
        .unwrap()
        .pop();
    // A 404, but for the bucket: a mistyped config, not 2 lost parts.
    let (nightly, hourly) = (FakeS3::start("other").await, d.hourly_s3.client());
    let nightly = jkbase_s3::S3Client::new(jkbase_s3::S3Config {
        endpoint: nightly.endpoint.clone(),
        region: "test".into(),
        bucket: "mistyped".into(),
        access_key: "AK".into(),
        secret_key: "SK".into(),
        allow_http: true,
        forbid_host: None,
    })
    .map(|c| (c, nightly))
    .unwrap();
    let from = Sources {
        nightly: &nightly.0,
        hourly: Some(&hourly),
        slow: None,
    };
    let before = contents(&d.live()).await;
    let e = restore(&d.control, &d.data, from, &d.host(), allow()).await;
    let e = format!("{:#}", e.unwrap_err());
    assert!(
        e.contains("fetching part") && e.contains("NoSuchBucket"),
        "{e}"
    );
    assert_eq!(contents(&d.live()).await, before);
    d.restored(&d.host(), &copy).await;
}

#[test]
fn only_the_servers_user_may_restore() {
    // SAFETY: geteuid has no preconditions and can't fail.
    let root = unsafe { libc::geteuid() } == 0;
    assert_eq!(install::check_owner(Path::new("/")).is_ok(), root);
    let own = tempfile::tempdir().unwrap();
    install::check_owner(own.path()).unwrap();
}

/// Anyone who can write the bucket can seal a record to our public keys, but not under the
/// project's data key.
#[tokio::test]
async fn a_copy_sealed_under_another_data_key_is_refused() {
    let mut u = up().await;
    u.put_sent(&["a"]).await;
    let copy = u
        .copy_under(&DataKey::generate(), CopySchedule::Nightly)
        .await;
    let d = u.stop();
    let e = d.refused(&d.recovery(), request(&copy)).await;
    assert!(e.contains("isn't sealed under"), "{e}");
    let e = d.refused(&d.host(), request(&copy)).await;
    assert!(e.contains("the copy's index: damaged"), "{e}");
}

impl Down {
    /// `rec` sent as another record, and `copy`'s row as it would be for it.
    async fn forge(&self, copy: &BackupCopy, rec: &CopyRecord) -> BackupCopy {
        let (name, put) = self.sender.send_record(rec).await.unwrap();
        let record = SentObject {
            name: name.clone(),
            version_id: put.version_id,
        };
        let (seq, main) = (copy.index_seq.unwrap(), copy.main.clone());
        self.control
            .record_files_copy(
                &copy.item,
                record,
                copy.taken_unix,
                seq,
                copy.schedule,
                main,
            )
            .unwrap();
        let all = self.control.list_backup_copies(&copy.item).unwrap();
        all.into_iter().find(|c| c.record.name == name).unwrap()
    }
}

/// The catalogue is ours; the record is only what the bucket gave us for it.
#[tokio::test]
async fn a_record_that_is_not_the_catalogues_is_refused() {
    let (d, copy) = copied(&["a"], CopySchedule::Nightly).await;
    let good = d.record(&d.s3, &copy).await;
    let mut other_main = good.clone();
    let main = other_main
        .files
        .iter_mut()
        .find(|f| f.role == FileRole::Main);
    main.unwrap().data_size += 1;
    let forged = [
        CopyRecord {
            item: ItemId::random(),
            ..good.clone()
        },
        CopyRecord {
            index_seq: Some(good.index_seq.unwrap() + 1),
            ..good.clone()
        },
        CopyRecord {
            taken_unix: good.taken_unix - 1,
            ..good.clone()
        },
        CopyRecord {
            schedule: jkbase_backup::CopySchedule::Hourly,
            ..good.clone()
        },
        other_main,
    ];
    for f in &forged {
        let copy = d.forge(&copy, f).await;
        let e = d.refused(&d.recovery(), request(&copy)).await;
        assert!(e.contains("not the one the catalogue describes"), "{e}");
    }
    let same = d.forge(&copy, &good).await;
    d.restored(&d.recovery(), &same).await;
}

/// Lists of a deleted project's copy: each reads well alone, and together they don't fit.
#[tokio::test]
async fn part_lists_that_disagree_with_the_index_are_refused() {
    let (d, copy) = copied(&["a", "b", "c"], CopySchedule::Nightly).await;
    let good = d.record(&d.s3, &copy).await;
    let mut parts = Vec::new();
    for l in good.files.iter().filter(|f| f.role == FileRole::PartList) {
        let l = jkbase_backup::fetch_part_list(&d.s3.client(), l, &d.work).await;
        parts.extend(l.unwrap());
    }
    d.recreate(TENANT);
    let key = DataKey::generate();
    let with = async |lists: Vec<Vec<jkbase_backup::FileRef>>| {
        let mut rec = good.clone();
        rec.files.retain(|f| f.role == FileRole::Main);
        for l in lists {
            rec.files
                .push(d.sender.send_part_list(&key, l).await.unwrap());
        }
        d.forge(&copy, &rec).await
    };
    let twice = with(vec![parts.clone(), vec![parts[0].clone()]]).await;
    let e = d.refused(&d.recovery(), request(&twice)).await;
    assert!(e.contains("twice"), "{e}");
    let mut other = parts.clone();
    other[0].data_sha256 = other[1].data_sha256.clone();
    let other = with(vec![other]).await;
    let e = d.refused(&d.recovery(), request(&other)).await;
    assert!(e.contains("disagree"), "{e}");
    let short = with(vec![parts[1..].to_vec()]).await;
    let e = d.refused(&d.recovery(), request(&short)).await;
    assert!(e.contains("no list of the copy names"), "{e}");
    let good = with(vec![parts]).await;
    d.restored(&d.recovery(), &good).await;
    assert_eq!(contents(&d.live()).await.len(), 3);
}

/// Hourly files expire after 2 days: the list leaves those copies out.
#[tokio::test]
async fn hourly_copies_are_offered_for_two_days_only() {
    let (_d, hourly) = copied(&["a"], CopySchedule::Hourly).await;
    let nightly = BackupCopy {
        schedule: CopySchedule::Nightly,
        ..hourly.clone()
    };
    let two_days = hourly.sent_unix + 2 * 24 * 60 * 60;
    assert!(pick::in_date(&hourly, two_days - 1));
    assert!(!pick::in_date(&hourly, two_days));
    assert!(pick::in_date(&nightly, two_days));
}
