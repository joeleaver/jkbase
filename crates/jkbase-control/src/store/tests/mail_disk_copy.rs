//! A mail disk's backup item: it is there with the disk, ends with the plane, and is nobody's setting.

use super::mailboxes::{NOW, ROOM, mbx, two};
use super::*;
use jkbase_backup::{ItemId, ItemKind};

/// `a`'s mail server came up, so it has a disk.
fn on(s: &Store) {
    let seen = s.mailbox_plane("a").unwrap().unwrap();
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
