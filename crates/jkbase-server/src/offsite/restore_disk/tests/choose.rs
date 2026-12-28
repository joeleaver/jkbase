//! Which copy is taken unasked, and which only when named.

use super::super::choose::{Stands, by_record, newest, standings};
use super::*;
use jkbase_backup::report::{FileIds, KeeperReport};

/// Of `P`: an older copy, and two later ones of one other file, `later` the last.
async fn three() -> (Old, BackupCopy, [BackupCopy; 2], [Vec<u8>; 2]) {
    let o = old().await;
    let (older, a) = o.copy(P, 1).await;
    let (first, b) = o.copy(P, 2).await;
    let later = o.repeat(&first, 1, "later");
    (o, older, [first, later], [a, b])
}

/// The keeper checks one copy of a file that many name: what it finds is so of them all.
#[tokio::test]
async fn a_file_known_bad_by_another_copy() {
    let (o, older, [first, later], [a, b]) = three().await;
    o.found_bad(&first);
    let l = o.lose();
    let said = l.done(&["--project", P, "--newest"]).await;
    l.assert_placed(P, &a, &older);
    let passed = format!(
        "  NOT the newest: 2 newer passed over:\n    later  found BAD, as another copy of the \
         same file\n    {}  found BAD\n",
        first.record.name
    );
    assert!(said.contains(&passed), "{said}");

    let named = ["--project", P, "--record", "later", "--replace", "--yes"];
    let e = l.refused(&named).await;
    assert!(e.contains("found BAD") && e.contains("--accept-bad"), "{e}");
    let said = l.done(&[&named[..], &["--accept-bad"]].concat()).await;
    let known = "ago (found BAD, as another copy of the same file).";
    assert!(said.contains(known), "{said}");
    l.assert_placed(P, &b, &later);
}

/// None that can be relied on: said, and the exit code too; the other project's is put back.
#[tokio::test]
async fn every_copy_known_bad() {
    let o = old().await;
    let (bad, _) = o.copy(P, 1).await;
    let (copy, other) = o.copy(OTHER, 1).await;
    o.found_bad(&bad);
    let l = o.lose();
    let said = l.done(&[]).await;
    let why = "Project shop: LOST its disk; nothing can be relied on of the copies";
    assert!(said.contains(why), "{said}");
    let r = l.run(&["--all"]).await;
    assert!(
        r.err.contains("nothing can be relied on of the copies"),
        "{}",
        r.err
    );
    assert_eq!(r.code, 1);
    assert!(!l.disk(P).exists());
    l.assert_placed(OTHER, &other, &copy);
}

/// Rows a wrong clock or a broken job made.
#[tokio::test]
async fn a_copy_that_cannot_be_what_it_says() {
    let (o, _, [first, later], _) = three().await;
    o.repeat(&first, 10 * 86_400, "to-come");
    for (n, size) in [0, 511, SIZE + 1].into_iter().enumerate() {
        let mut odd = first.clone();
        odd.main.as_mut().unwrap().data_size = size;
        o.repeat(&odd, 2 + n as u64, &format!("size-{size}"));
    }
    let now = now_unix();
    let n = newest(&o.r.store, P, Kind::App, now).unwrap();
    assert_eq!(n.picked.copy, later);
    let names: Vec<_> = n.passed_over.iter().map(|(r, _)| r.as_str()).collect();
    let last = format!("size-{}", SIZE + 1);
    assert_eq!(names, ["to-come", &last, "size-511", "size-0"]);
    for (record, why) in &n.passed_over[1..] {
        assert_eq!(*why, "of no size a disk can have");
        assert!(by_record(&o.r.store, P, Kind::App, record, true).is_err());
    }
    assert!(by_record(&o.r.store, P, Kind::App, "to-come", false).is_ok());
}

/// Backups turned off since: the owner may have meant that data to go, so only when named.
#[tokio::test]
async fn a_copy_from_before_backups_were_turned_off() {
    let o = old().await;
    let (copy, image) = o.copy(P, 1).await;
    Rig::turn_off(&o.r.store, &o.of[P].0);
    Rig::turn_off(&o.r.store, &o.of[OTHER].0);
    let all = standings(&o.r.store, Path::new("/nowhere"), Kind::App).unwrap();
    let why = all.iter().map(|(_, s)| match s {
        Ok(Stands::NoCopy(why)) => *why,
        _ => panic!("not without a copy"),
    });
    let why: Vec<_> = why.collect();
    assert_eq!(
        why,
        [
            "its backups are off",
            "its backups were turned off: an older copy only with --record"
        ]
    );
    let l = o.lose();
    l.done(&["--all"]).await;
    assert!(!l.disk(P).exists());
    l.refused(&["--project", P, "--newest"]).await;
    l.done(&["--project", P, "--record", &copy.record.name])
        .await;
    l.assert_placed(P, &image, &copy);
}

/// A mark is of one file, of one project: never of another that took its name.
#[tokio::test]
async fn a_mark_holds_only_for_the_disk_it_was_written_for() {
    let (l, p, _) = lost().await;
    l.done(&["--all"]).await;
    let copy = l.copies(P).remove(0);
    assert_eq!(l.mark(P).unwrap().taken_unix, copy.taken_unix);
    // Grown or written to, it is the same disk.
    let f = File::options().write(true).open(l.disk(P)).unwrap();
    f.set_len(2 * SIZE).unwrap();
    assert!(l.mark(P).is_some());
    // Another with the same bytes isn't, nor one that got its inode's number.
    let mark = l.places(P).mark;
    let text = std::fs::read_to_string(&mark).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let inode = json["file"]["inode"].as_u64().unwrap();
    assert_eq!(inode, l.disk(P).metadata().unwrap().ino());
    json["file"]["inode"] = (inode + 1).into();
    std::fs::write(&mark, json.to_string()).unwrap();
    assert!(l.mark(P).is_none(), "told by its birth time alone");
    std::fs::remove_file(l.disk(P)).unwrap();
    assert!(l.mark(P).is_none());
    l.make_disk(P, &p);
    assert!(l.mark(P).is_none());
    json["file"]["inode"] = l.disk(P).metadata().unwrap().ino().into();
    std::fs::write(&mark, json.to_string()).unwrap();
    assert!(l.mark(P).is_none(), "told by its number alone");
    std::fs::write(&mark, "{").unwrap();
    assert!(l.mark(P).is_none());
    std::fs::remove_file(&mark).unwrap();
    assert!(l.mark(P).is_none());

    // The name, disk and mark of another incarnation.
    let control = l.control();
    assert!(
        mark::restored(&l.data(), &control, OTHER)
            .unwrap()
            .is_some()
    );
    let mut q = control.get_project(OTHER).unwrap().unwrap();
    control.delete_project(OTHER).unwrap();
    q.generation = None;
    control.create_project(&q).unwrap();
    assert!(
        mark::restored(&l.data(), &control, OTHER)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn the_list() {
    let (o, older, [first, _], _) = three().await;
    o.found_bad(&older);
    let l = o.lose();
    let said = l.done(&["--project", P]).await;
    let lines: Vec<_> = said.lines().collect();
    assert_eq!(lines.len(), 4, "{said}");
    assert!(lines[0].starts_with(&older.record.name), "{said}");
    assert!(lines[0].ends_with("found BAD, of its disk"), "{said}");
    assert!(lines[1].starts_with(&first.record.name), "{said}");
    let sized = format!("  {SIZE} bytes, not checked, of its disk");
    assert!(lines[1].ends_with(&sized), "{said}");
    assert!(lines[2].starts_with("later  taken "), "{said}");
    l.done(&["--project", P, "--newest"]).await;
    let said = l.done(&["--project", P]).await;
    assert!(said.contains("Its disk here was put back "), "{said}");
    assert!(!l.kept(P).iter().any(|_| true));
    let kinds = l.control().list_backup_items(P).unwrap();
    assert!(kinds.iter().all(|(_, i)| i.kind == ItemKind::Disk));
}

/// The keeper says that the file is gone; a copy recorded after that names it too.
#[tokio::test]
async fn a_file_known_gone_by_another_copy() {
    let (o, older, [first, later], [a, _]) = three().await;
    let file = &first.main.as_ref().unwrap().file_id;
    let file = jkbase_seal::ObjectId::from_hex(file).unwrap();
    let report: KeeperReport = serde_json::from_value(serde_json::json!({
        "format": 1, "seq": 1, "bucket": "nightly", "run_unix": now_unix(), "deletion": "off",
        "verdicts": [], "gone": FileIds::new([file]), "gone_copies": [], "alerts": [],
    }))
    .unwrap();
    assert_eq!(o.r.store.record_copies_there(&report).unwrap(), 2);
    o.repeat(&first, 2, "after-that");
    let l = o.lose();
    let said = l.done(&["--project", P, "--newest"]).await;
    l.assert_placed(P, &a, &older);
    let passed = format!(
        "3 newer passed over:\n    after-that  GONE or may be, as another copy of the same file\n    \
         {}  GONE in part, or may be\n    {}  GONE in part, or may be\n",
        later.record.name, first.record.name
    );
    assert!(said.contains(&passed), "{said}");
}
