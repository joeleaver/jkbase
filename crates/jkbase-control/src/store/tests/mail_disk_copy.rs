//! A mail disk's backup item: it is there with the disk, ends with the plane, and is nobody's setting.

use super::mailboxes::{NOW, ROOM, mbx, two};
use super::*;
use jkbase_backup::{ItemId, ItemKind};
use test_support::BadRow;

/// `a`'s mail server came up, so it has a disk.
fn on(s: &Store) {
    on_of(s, "a");
}

fn on_of(s: &Store, project: &str) {
    let seen = s.mailbox_plane(project).unwrap().unwrap();
    let seen = s.record_mail_vm(&seen).unwrap().plane;
    s.step_mailbox_plane(&seen, PlaneStep::On).unwrap().unwrap();
}

fn items(s: &Store) -> Vec<ItemId> {
    s.mail_disks().unwrap().iter().map(|d| d.item).collect()
}

#[test]
fn every_disk_has_an_item_and_no_disk_none() {
    let (_d, s) = two();
    assert!(items(&s).is_empty(), "no VM ever came up");
    assert_eq!(s.mail_disk_item("a", &mbx(&s, "a")).unwrap(), None);
    on(&s);
    let first = items(&s);
    assert_eq!(first.len(), 1);
    assert_eq!(items(&s), first, "the same from then on");
    let row = s.get_backup_item(&first[0]).unwrap().unwrap();
    assert_eq!(row.kind, ItemKind::Mail);
    assert_eq!(row.what, format!("mail-disk:{}", mbx(&s, "a")));
    assert!(row.noted, "nothing was sent of it");
    assert_eq!(
        s.mail_disk_item("a", &mbx(&s, "a")).unwrap(),
        Some(first[0])
    );
    assert!(!s.get_backup_item(&first[0]).unwrap().unwrap().noted);
}

/// Revoked it keeps its disk, so its backup too; and the app's setting doesn't reach it.
#[test]
fn nothing_but_the_planes_end_ends_it() {
    let (_d, s) = two();
    on(&s);
    let item = items(&s);
    s.mail_disk_item("a", &mbx(&s, "a")).unwrap();
    let p = s.get_project("a").unwrap().unwrap();
    let generation = p.generation.clone().unwrap();
    let price = jkbase_common::disk_backup::PRICING.micro_usd_per_gb_month;
    for set in [Some(price), None] {
        s.set_disk_backup("a", &generation, set).unwrap();
        assert_eq!(items(&s), item);
    }
    assert!(s.disk_backup_on(&p).unwrap().is_none());
    s.revoke_mail("a", "why", NOW).unwrap();
    assert_eq!(
        s.mailbox_plane("a").unwrap().unwrap().state,
        PlaneState::Revoked
    );
    assert_eq!(items(&s), item);
}

/// The copies of a plane that is gone are let go, and the next one's are its own.
#[test]
fn a_plane_made_anew_has_another_item() {
    let (_d, s) = two();
    on(&s);
    let (old, was) = (items(&s)[0], mbx(&s, "a"));
    s.mail_disk_item("a", &was).unwrap();
    s.delete_mailbox_plane("a", NOW).unwrap();
    assert!(
        s.get_backup_item(&old)
            .unwrap()
            .unwrap()
            .retired_unix
            .is_some()
    );
    assert_eq!(s.pending_retire_notes().unwrap(), [old]);
    s.mail_vm_removed(&was).unwrap();
    s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap();
    on(&s);
    assert_eq!(
        s.mail_disk_item("a", &was).unwrap(),
        None,
        "the old one is gone"
    );
    let new = items(&s);
    assert_eq!(new.len(), 1);
    assert_ne!(new[0], old);
}

#[test]
fn it_is_made_by_nothing_else_and_never_billed() {
    let (_d, s) = two();
    on(&s);
    let p = s.get_project("a").unwrap().unwrap();
    let generation = p.generation.clone().unwrap();
    let what = mail_disk_what(&mbx(&s, "a"));
    assert!(
        s.backup_item("a", &generation, ItemKind::Mail, &what)
            .is_err()
    );
    let item = s.mail_disk_item("a", &mbx(&s, "a")).unwrap().unwrap();
    let main = CopyFile {
        file_id: "00".repeat(16),
        version_id: "1".into(),
        sealed_size: 1,
        sealed_sha256: "00".repeat(32),
        inner_size: 1,
        encoding: "zstd".into(),
        data_size: 512,
        data_sha256: "00".repeat(32),
    };
    let sent = SentObject {
        name: "r/1".into(),
        version_id: "1".into(),
    };
    s.record_mail_disk_copy(&item, sent, 5, main).unwrap();
    assert_eq!(s.list_backup_copies(&item).unwrap()[0].billed_bytes, None);
    assert!(s.disk_billed(&p, u64::MAX / 2).unwrap().is_empty());
}

fn is_retired(s: &Store, item: &ItemId) -> bool {
    let row = s.get_backup_item(item).unwrap().unwrap();
    row.retired_unix.is_some()
}

/// Whether the plane's row or its item's can't be read: the others' disks are copied all the same.
#[test]
fn a_row_that_cant_be_read_keeps_no_other_from_its_copy() {
    let (_d, s) = two();
    for p in ["a", "b"] {
        on_of(&s, p);
    }
    let both = items(&s);
    assert_eq!(both.len(), 2);
    let a = s.mail_disk_item("a", &mbx(&s, "a")).unwrap().unwrap();
    let mend = BadRow::Item.plant(&s, &a);
    assert_eq!(items(&s), both, "the item's row: for its copy to fail");
    assert!(s.mail_disk_item("a", &mbx(&s, "a")).is_err());
    mend();
    // One that doesn't even say whose it is may be anything's: a new one is made, once.
    test_support::plant_item_row(&s, &a, b"{");
    let anew = items(&s);
    assert!(anew.len() == 2 && !anew.contains(&a));
    assert_eq!(items(&s), anew);

    let (_d, s) = two();
    for p in ["a", "b"] {
        on_of(&s, p);
    }
    let b = s.mail_disks().unwrap();
    let b = b.iter().find(|d| d.project.id == "b").unwrap().item;
    s.plant_plane_row("a", Some(b"{"));
    assert_eq!(items(&s), [b], "the plane's");
}

/// An older server drops a plane and not its item, and may make another plane since.
#[test]
fn opened_again_it_retires_what_no_plane_owns() {
    let (dir, mut s) = two();
    for p in ["a", "b"] {
        on_of(&s, p);
    }
    let all = s.mail_disks().unwrap();
    let of = |p: &str| all.iter().find(|d| d.project.id == p).unwrap().item;
    let (a, b) = (of("a"), of("b"));
    // Sent for once, or a retired one is just deleted.
    for p in ["a", "b"] {
        s.mail_disk_item(p, &mbx(&s, p)).unwrap().unwrap();
    }
    let reopen = |s: Store| {
        drop(s);
        Store::open(&dir.path().join("c.redb")).unwrap()
    };
    // Its own plane's, on or unreadable, stays.
    s = reopen(s);
    assert!(!is_retired(&s, &a) && !is_retired(&s, &b));
    let mbx_id = mbx(&s, "a");
    let newer = format!(r#"{{"mbx_id":"{mbx_id}","state":"moving"}}"#);
    for row in [b"{".as_slice(), newer.as_bytes()] {
        s.plant_plane_row("a", Some(row));
        s = reopen(s);
        assert!(!is_retired(&s, &a));
    }
    s.plant_plane_row("a", None);
    s.plant_plane_row("b", Some(br#"{"mbx_id":"another"}"#));
    s = reopen(s);
    assert!(is_retired(&s, &a), "no plane");
    assert!(is_retired(&s, &b), "made anew");
}

/// Until then it is still not the new plane's.
#[test]
fn an_item_left_by_another_plane_is_not_this_ones() {
    let (_d, s) = two();
    on(&s);
    assert_eq!(items(&s).len(), 1);
    let p = s.get_project("a").unwrap().unwrap();
    assert!(s.mail_disk_row(&p, &mbx(&s, "a")).unwrap().is_some());
    assert!(s.mail_disk_row(&p, "another").unwrap().is_none());
}

/// An unchanged disk has many copies of one file, of which one is checked; and what is known of that
/// file holds for all of them.
#[test]
fn a_copy_of_a_file_known_bad_is_not_relied_on() {
    let (_d, s) = two();
    on(&s);
    let item = s.mail_disk_item("a", &mbx(&s, "a")).unwrap().unwrap();
    let copy = |name: &str, taken, file: &str| {
        let sent = SentObject {
            name: name.into(),
            version_id: "v".into(),
        };
        let main = CopyFile {
            file_id: file.repeat(16),
            version_id: "1".into(),
            sealed_size: 1,
            sealed_sha256: "00".repeat(32),
            inner_size: 1,
            encoding: "zstd".into(),
            data_size: 512,
            data_sha256: "00".repeat(32),
        };
        s.record_mail_disk_copy(&item, sent, taken, main).unwrap();
    };
    let fit = || {
        let f = s.fit_mail_copies(&item, 100).unwrap();
        let taken = |c: Option<BackupCopy>| c.map(|c| c.taken_unix);
        (taken(f.last), taken(f.checked), f.newest_bad)
    };
    assert_eq!(fit(), (None, None, false));
    copy("r/1", 10, "01");
    s.record_copy_verdict("r/1", "v", true, 11).unwrap();
    copy("r/2", 20, "02");
    copy("r/3", 30, "02");
    assert_eq!(fit(), (Some(30), Some(10), false));
    s.record_copy_verdict("r/2", "v", false, 31).unwrap();
    assert_eq!(fit(), (Some(10), Some(10), true), "3 is the same bad file");
    copy("r/4", 40, "03");
    assert_eq!(fit(), (Some(40), Some(10), false));
}
