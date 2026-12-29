use super::super::places::{are_of, check, check_for, claim, may_delete, unclaim};
use super::*;
use jkbase_control::store::MailVmLeft;
use serde_json::json;

const AT: u64 = 1_790_000_000_000_000;

fn plane(row: Option<(u64, bool)>) -> MailboxPlane {
    let restore = row.map(|(at, through)| {
        json!({"restored_at": at, "taken_unix": 5, "through_unix": through.then_some(9)})
    });
    serde_json::from_value(json!({
        "mbx_id": "mbx1", "project_id": "shop", "tenant_id": "t", "generation": "g",
        "state": "starting", "max_mailboxes": 1, "created_unix": 0, "vm_recorded": true,
        "disk_made": true, "restore": restore,
    }))
    .unwrap()
}

/// A disk of the plane, and the mark of a restore at `AT` that put it there.
fn marked() -> (tempfile::TempDir, Mark) {
    let dir = tempfile::tempdir().unwrap();
    claim(dir.path(), &plane(None), true).unwrap();
    let disk = disk(dir.path(), "shop");
    std::fs::write(&disk, b"copy").unwrap();
    let mark = Mark {
        restored_at: AT,
        taken_unix: 5,
        record: "r/1".into(),
        file: FileIs::of(&disk.metadata().unwrap()).unwrap(),
        before: None,
        fit_before: false,
    };
    put(dir.path(), &plane(None), &mark).unwrap();
    (dir, mark)
}

fn end_row(restored_at: u64) -> Stands {
    Stands::EndRow {
        restored_at,
        taken_unix: 5,
    }
}

fn another_image(d: &Path) {
    let other = d.join("other");
    std::fs::write(&other, b"the one from before").unwrap();
    std::fs::rename(other, disk(d, "shop")).unwrap();
}

#[test]
fn a_marked_disk_boots_only_if_the_store_holds_that_very_restore() {
    let (dir, _) = marked();
    let d = dir.path();
    for row in [
        None,
        Some((AT - 1, true)),
        Some((AT - 1, false)),
        Some((AT + 1, false)),
    ] {
        let e = check(d, &plane(row)).unwrap_err().to_string();
        assert!(e.contains("doesn't hold it"), "{row:?}: {e}");
        let again = Stands::HoldAgain {
            restored_at: AT,
            taken_unix: 5,
        };
        assert_eq!(stands(d, &plane(row)).unwrap(), again, "{row:?}");
    }
    let held = plane(Some((AT, false)));
    check_for(d, &held, Some(AT)).unwrap();
    for steps in [None, Some(AT - 1)] {
        let e = check_for(d, &held, steps).unwrap_err().to_string();
        assert!(e.contains("outstanding"), "{e}");
    }
    assert_eq!(stands(d, &held).unwrap(), Stands::Held);
    claim(d, &held, false).expect("still the plane's");
    assert!(unmark(d, &held, 9).is_err(), "not through");
}

#[test]
fn a_mark_whose_image_isnt_there_boots_nothing() {
    for there in ["nothing", "the one from before", "another"] {
        let (dir, mut mark) = marked();
        let d = dir.path();
        match there {
            "nothing" => std::fs::remove_file(disk(d, "shop")).unwrap(),
            _ => another_image(d),
        }
        let mut says = "cut short";
        if there == "the one from before" {
            mark.before = FileIs::of(&disk(d, "shop").metadata().unwrap());
            put(d, &plane(None), &mark).unwrap();
        } else if there == "another" {
            says = "neither the copy put back nor the one before it";
        }
        for row in [None, Some((AT, false)), Some((AT - 1, true))] {
            let e = check(d, &plane(row)).unwrap_err().to_string();
            assert!(e.contains(says), "{there}: {e}");
            assert_eq!(stands(d, &plane(row)).unwrap(), Stands::CutShort);
        }
        assert!(say_through(d, &plane(Some((AT, false))), 9).is_err());
    }
}

/// An inode number is given out again at once: only with its birth it names a file.
#[test]
fn a_file_of_the_same_number_born_later_is_another() {
    let (dir, _) = marked();
    let d = dir.path();
    let at = marker(d, "shop");
    let (id, text) = std::fs::read_to_string(&at)
        .map(|t| {
            t.split_once('\n')
                .map(|(a, b)| (a.to_string(), b.to_string()))
        })
        .unwrap()
        .unwrap();
    let mut mark: serde_json::Value = serde_json::from_str(&text).unwrap();
    let born = mark["file"]["born_unix_ns"].as_u64().unwrap();
    mark["file"]["born_unix_ns"] = (born - 1).into();
    std::fs::write(&at, format!("{id}\n{mark}")).unwrap();
    let held = plane(Some((AT, false)));
    assert_eq!(stands(d, &held).unwrap(), Stands::CutShort);
    assert!(check_for(d, &held, Some(AT)).is_err());
}

/// Killed after each step of the end, and then with a store of the middle of the hold.
#[test]
fn the_end_of_the_hold_step_by_step() {
    let (dir, _) = marked();
    let d = dir.path();
    let (held, over) = (plane(Some((AT, false))), plane(Some((AT, true))));
    say_through(d, &held, 9).unwrap();
    assert_eq!(stands(d, &held).unwrap(), end_row(AT));
    say_through(d, &held, 9).expect("again");
    assert_eq!(stands(d, &over).unwrap(), Stands::Unmark);
    check(d, &over).unwrap();
    unmark(d, &over, 9).unwrap();
    unmark(d, &over, 9).expect("again");
    assert_eq!(stands(d, &over).unwrap(), Stands::No);
    let plain = std::fs::read_to_string(marker(d, "shop")).unwrap();
    assert_eq!(plain, "mbx1", "an older server may have it again");

    // An upgrade that was undone gave the disk another inode.
    another_image(d);
    check(d, &over).unwrap();
    assert_eq!(stands(d, &held).unwrap(), end_row(AT));
    let earlier = plane(Some((AT - 1, false)));
    assert_eq!(stands(d, &earlier).unwrap(), end_row(AT));
    let later = plane(Some((AT + 1, false)));
    assert_eq!(stands(d, &later).unwrap(), Stands::Held);
    // A store of before the restore, or an older server dropped it.
    assert_eq!(stands(d, &plane(None)).unwrap(), end_row(AT));
    let before = plane(Some((AT - 1, true)));
    assert_eq!(stands(d, &before).unwrap(), end_row(AT));
}

/// The row is told last but one, so it is right though the file beside the disk is lost.
#[test]
fn a_row_that_says_through_is_believed() {
    let (dir, _) = marked();
    let (d, over) = (dir.path(), plane(Some((AT, true))));
    another_image(d);
    check(d, &over).unwrap();
    assert_eq!(stands(d, &over).unwrap(), Stands::Unmark);
    unmark(d, &over, 9).unwrap();
    assert_eq!(through(d, &over).unwrap().unwrap().restored_at, AT);
    assert_eq!(stands(d, &over).unwrap(), Stands::No);
}

/// The same copy once more: what was said of the last restore says nothing of this one.
#[test]
fn a_later_restore_isnt_through() {
    let (dir, mark) = marked();
    let d = dir.path();
    say_through(d, &plane(Some((AT, false))), 9).unwrap();
    let later = Mark {
        restored_at: AT + 1,
        ..mark
    };
    put(d, &plane(None), &later).unwrap();
    assert!(check(d, &plane(Some((AT, true)))).is_err());
    let stand = stands(d, &plane(Some((AT, true)))).unwrap();
    assert!(matches!(stand, Stands::HoldAgain { restored_at, .. } if restored_at == AT + 1));
}

#[test]
fn a_mark_that_cant_be_read_boots_nothing() {
    let (dir, _) = marked();
    let held = plane(Some((AT, false)));
    std::fs::write(marker(dir.path(), "shop"), "mbx1\n{\"restored_at\":").unwrap();
    assert!(check(dir.path(), &held).is_err());
    assert!(stands(dir.path(), &held).is_err());
}

/// The row's upgrade was of the disk before: putting that one's copy back would replace the restored.
#[test]
fn no_upgrade_is_undone_over_a_marked_disk() {
    let (dir, _) = marked();
    let held = plane(Some((AT, false)));
    assert!(are_of(dir.path(), &held).is_err());
    say_through(dir.path(), &held, 9).unwrap();
    assert!(are_of(dir.path(), &held).unwrap());
}

#[test]
fn it_all_goes_with_the_disk() {
    let (dir, mark) = marked();
    let d = dir.path();
    say_through(d, &plane(Some((AT, false))), 9).unwrap();
    let left = |id: &str| {
        [MailVmLeft {
            mbx_id: id.into(),
            project_id: "shop".into(),
            deleted_unix: 0,
        }]
    };
    assert!(may_delete(d, "shop", &left("mbx2")).is_err());
    may_delete(d, "shop", &left("mbx1")).expect("marked, it is still its plane's");
    std::fs::remove_file(disk(d, "shop")).unwrap();
    unclaim(d, "shop").unwrap();
    let disks = vm_paths::data_disks(d, VmRole::Mail);
    assert_eq!(std::fs::read_dir(disks).unwrap().count(), 0);
    let mut next = plane(None);
    next.mbx_id = "mbx2".into();
    put(d, &next, &mark).unwrap();
    assert!(put(d, &plane(None), &mark).is_err(), "another plane's");
}
