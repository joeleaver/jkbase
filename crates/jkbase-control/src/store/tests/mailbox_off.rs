//! Mailboxes switched off, their mail deleted, and a project's deletion that asks about it.

use super::mailbox_held::{accept, one, ready, target, to};
use super::mailboxes::{FREE, NOW, ROOM, mbx, spoil, two};
use super::*;
use crate::store::test_support::{by, mail_sender};
use jkbase_common::mail_inbound::DeliverResponse;
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;

const JO: &str = "jo@a.example";

fn plane(s: &Store) -> MailboxPlane {
    s.mailbox_plane("a").unwrap().unwrap()
}

fn off(s: &Store) -> PlaneDisable {
    s.disable_mailboxes("a", "t1", NOW).unwrap()
}

fn enable(s: &Store) -> PlaneEnable {
    s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap()
}

fn delete(s: &Store) -> PlaneDelete {
    s.delete_mailboxes("a", "t1", NOW).unwrap()
}

/// The VM is recorded, and its server answers.
fn on(s: &Store) -> MailboxPlane {
    let seen = s.record_mail_vm(&plane(s)).unwrap().plane;
    s.step_mailbox_plane(&seen, PlaneStep::On).unwrap().unwrap()
}

fn as_state(s: &Store, state: &str) {
    let mut p = serde_json::to_value(plane(s)).unwrap();
    p["state"] = state.into();
    let txn = s.db.begin_write().unwrap();
    let row = p.to_string();
    txn.open_table(MAILBOX_PLANE)
        .unwrap()
        .insert("a", row.as_bytes())
        .unwrap();
    txn.commit().unwrap();
}

#[test]
fn off_and_on_again_is_the_same_plane_with_all_it_had() {
    let (_d, s, jo) = one();
    on(&s);
    let list = s.list_mailboxes("a").unwrap();
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let was = plane(&s);
    let item = s.mail_disks().unwrap();

    let PlaneDisable::Disabled(p) = off(&s) else {
        panic!("not off");
    };
    assert_eq!((p.state, &p.mbx_id), (PlaneState::Off, &was.mbx_id));
    assert!(p.had_disk() && s.mail_vm_may_run("a").is_err());
    assert_eq!(
        p.reserved_mem_mib, MAIL_VM_SHARE_MIB,
        "its VM isn't dead yet"
    );
    assert_eq!(s.mailbox_rcpt(JO).unwrap(), MailboxRcpt::TryLater);
    assert!(s.mail_vm_stopped(&p).unwrap());
    assert_eq!(plane(&s).reserved_mem_mib, 0);
    assert_eq!(
        s.mail_disks().unwrap().len(),
        item.len(),
        "its copies go on"
    );

    // Twice changes nothing, and says so.
    let seen = plane(&s);
    assert_eq!(off(&s), PlaneDisable::Already(seen.clone()));
    assert_eq!(plane(&s), seen);
    let log = s.mailbox_changes("a", 10).unwrap();
    assert_eq!(log.iter().filter(|e| e.what == "disable").count(), 1);
    assert!(log.iter().any(|e| e.what == "disable" && e.who == "t1"));

    assert!(matches!(enable(&s), PlaneEnable::Enabled(_)));
    assert_eq!(plane(&s).mbx_id, was.mbx_id);
    on(&s);
    assert_eq!(s.list_mailboxes("a").unwrap(), list);
    assert!(matches!(
        s.mailbox_rcpt(JO).unwrap(),
        MailboxRcpt::Take { .. }
    ));
    ready(&s, &target(&s, &jo), "in_01");
}

/// From every state, and what was under way then finds nothing to write to.
#[test]
fn whatever_was_under_way_when_it_was_switched_off_is_over() {
    // Never recorded: nothing of it can be on the host, and the memory is back at once.
    let (_d, s) = two();
    let seen = plane(&s);
    off(&s);
    assert_eq!(plane(&s).reserved_mem_mib, 0);
    assert!(s.record_mail_vm(&seen).is_err());

    // A boot that ends late, also after it was enabled again.
    let (_d, s) = two();
    let seen = s.record_mail_vm(&plane(&s)).unwrap().plane;
    off(&s);
    let stopping = plane(&s);
    assert_eq!(s.step_mailbox_plane(&seen, PlaneStep::On).unwrap(), None);
    assert_eq!(plane(&s).state, PlaneState::Off);
    enable(&s);
    assert_eq!(s.step_mailbox_plane(&seen, PlaneStep::On).unwrap(), None);
    assert!(!s.mail_vm_stopped(&stopping).unwrap(), "it has its memory");
    assert_eq!(plane(&s).state, PlaneState::Starting);
    assert_eq!(plane(&s).reserved_mem_mib, MAIL_VM_SHARE_MIB);

    // An upgrade: its record outlives it, so that the keeper undoes it.
    let (_d, s) = two();
    let seen = on(&s);
    s.begin_mail_upgrade(&seen, false, NOW).unwrap();
    let seen = plane(&s);
    assert_eq!(seen.state, PlaneState::Upgrading);
    off(&s);
    assert_eq!(s.step_mail_upgrade(&seen, UpgradeMove::Copy).unwrap(), None);
    assert!(plane(&s).in_upgrade() && plane(&s).disk_in_between());

    let (_d, s) = two();
    let seen = on(&s);
    s.step_mailbox_plane(&seen, PlaneStep::Failed("x")).unwrap();
    off(&s);
    assert_eq!(
        (plane(&s).state, plane(&s).failure),
        (PlaneState::Off, None)
    );

    // A newer version's state can't be written back.
    let (_d, s) = two();
    as_state(&s, "moving");
    assert_eq!(off(&s), PlaneDisable::Unknown);
    assert_eq!(delete(&s), PlaneDelete::NotOff(PlaneState::Unknown));
}

#[test]
fn a_restore_waits_while_they_are_off_and_goes_with_their_mail() {
    let (_d, s) = two();
    on(&s);
    let id = mbx(&s, "a");
    s.hold_restored_mail("a", &id, 5, 1, NOW).unwrap();
    off(&s);
    assert!(plane(&s).in_restore());
    s.hold_restored_mail("a", &id, 5, 1, NOW).unwrap();
    assert_eq!(plane(&s).state, PlaneState::Off);
    enable(&s);
    assert!(plane(&s).in_restore());
    off(&s);
    assert!(matches!(delete(&s), PlaneDelete::Deleted(_)));
    assert!(s.hold_restored_mail("a", &id, 5, 1, NOW).is_err());
}

/// Approving a project doesn't switch on what its owner switched off.
#[test]
fn off_stays_off_through_a_revoke_and_a_new_approval() {
    let (_d, s) = two();
    on(&s);
    off(&s);
    s.revoke_mail("a", "", NOW).unwrap();
    // Taking away needs no approval; there is nothing to do.
    assert!(matches!(off(&s), PlaneDisable::Already(_)));
    s.approve_mail("a", "", NOW).unwrap();
    assert!(s.mail_vm_may_run("a").is_err());
    assert_eq!(
        s.mailbox_rcpt("x@a.example").unwrap(),
        MailboxRcpt::NotAMailbox
    );
    assert!(!plane(&s).state.keeps_names());
    assert!(matches!(enable(&s), PlaneEnable::Enabled(_)));
}

#[test]
fn deleting_the_mail_leaves_the_project_its_domain_and_its_limit() {
    let (_d, s, jo) = one();
    on(&s);
    s.set_max_mailboxes("a", 3, NOW).unwrap();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let was = plane(&s);
    assert_eq!(delete(&s), PlaneDelete::NotOff(PlaneState::On));
    assert_eq!(plane(&s), was, "nothing is written");
    off(&s);
    let beside = || {
        let domains = s.list_mail_domains("a").unwrap();
        format!("{:?} {domains:?}", s.get_project("a").unwrap())
    };
    let was_beside = beside();
    let needs = s.needs().unwrap();
    let other = s.mailbox_plane("b").unwrap();

    assert!(matches!(delete(&s), PlaneDelete::Deleted(p) if p.mbx_id == was.mbx_id));
    assert_eq!(s.mailbox_plane("a").unwrap(), None);
    assert_eq!(delete(&s), PlaneDelete::NotEnabled);
    assert_eq!(off(&s), PlaneDisable::NotEnabled);
    // The edge may drop what it still has of it, and the disk isn't copied again.
    assert!(matches!(
        s.mailbox_delivery(&t, "in_01").unwrap(),
        MailboxDelivery::Answer(DeliverResponse::Purged)
    ));
    assert!(s.mail_disks().unwrap().is_empty());
    assert_eq!(s.mailbox_rcpt(JO).unwrap(), MailboxRcpt::NotAMailbox);
    // The server may delete the VM and the disk because the store says so.
    let left = s.mail_vms_to_remove().unwrap();
    assert_eq!((left.len(), &left[0].mbx_id), (1, &was.mbx_id));

    assert_eq!(beside(), was_beside);
    assert!(s.mail_approved("a").unwrap());
    assert_eq!(s.needs().unwrap(), needs, "a need is never taken back");
    assert_eq!(s.mailbox_plane("b").unwrap(), other);

    // Afresh: another plane, that waits for the old one's VM. The operator's limit isn't lifted.
    assert!(matches!(enable(&s), PlaneEnable::Enabled(_)));
    assert_ne!(plane(&s).mbx_id, was.mbx_id);
    assert_eq!(plane(&s).max_mailboxes, 3);
    assert!(s.list_mailboxes("a").unwrap().unwrap().is_empty());
    assert!(s.mail_vm_may_run("a").is_err());
    assert!(s.mail_vm_removed(&was.mbx_id).unwrap());
    assert!(s.mail_vm_may_run("a").is_ok());
}

#[test]
fn only_the_owner_and_only_of_this_incarnation() {
    let (_d, s) = two();
    let was = plane(&s);
    for who in ["t2", ""] {
        let no = s.disable_mailboxes("a", who, NOW).unwrap();
        assert_eq!(no, PlaneDisable::ProjectGone);
        let no = s.delete_mailboxes("a", who, NOW).unwrap();
        assert_eq!(no, PlaneDelete::ProjectGone);
    }
    assert_eq!(plane(&s), was);
    // Deleted and made again under its name, with the cleanup of the first one still to come.
    let mut again = s.get_project("a").unwrap().unwrap();
    again.generation = None;
    s.delete_project("a").unwrap();
    s.clear_project_tombstone("a").unwrap();
    s.create_project(&again).unwrap();
    assert_eq!(off(&s), PlaneDisable::NotEnabled);
    assert_eq!(delete(&s), PlaneDelete::NotEnabled);
}

#[test]
fn a_revoked_projects_mail_can_be_deleted() {
    let (_d, s, _) = one();
    on(&s);
    s.revoke_mail("a", "", NOW).unwrap();
    assert!(matches!(delete(&s), PlaneDelete::Deleted(_)));
    s.approve_mail("a", "", NOW).unwrap();
    assert!(matches!(enable(&s), PlaneEnable::Enabled(_)));
}

#[test]
fn a_project_with_mail_is_deleted_only_with_a_word_about_it() {
    let has = |s: &Store| match s.tombstone_project_with("a", false).unwrap() {
        ProjectDelete::HasMail(n) => n,
        other => panic!("{other:?}"),
    };
    let (_d, s, _) = one();
    let rows = || {
        let project = format!("{:?}", s.get_project("a").unwrap());
        (project, s.mailbox_plane("a").unwrap())
    };
    let before = rows();
    assert_eq!(has(&s), Some(1));
    assert_eq!(rows(), before);
    assert!(s.get_project_tombstone("a").unwrap().is_none());
    // Off, revoked, or only the row of a deleted mailbox that can come back: the mail is there.
    off(&s);
    assert_eq!(has(&s), Some(1));
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    s.revoke_mail("a", "", NOW).unwrap();
    assert_eq!(has(&s), Some(1));
    spoil(&s, JO, b"{");
    assert_eq!(has(&s), Some(1));
    let done = s.tombstone_project_with("a", true).unwrap();
    assert!(matches!(done, ProjectDelete::Deleted(p) if p.id == "a"));
    // The cleanup is still to come: the next one of the name isn't asked for the last one's mail.
    let again = s.tombstone_project_with("a", false).unwrap();
    assert!(matches!(again, ProjectDelete::NotFound));

    // Enabled, but no mailbox ever made: there is nothing to lose.
    let (_d, s) = two();
    let done = s.tombstone_project_with("a", false).unwrap();
    assert!(matches!(done, ProjectDelete::Deleted(_)));
    // A row that can't be read may be of mail.
    let (_d, s) = two();
    let txn = s.db.begin_write().unwrap();
    txn.open_table(MAILBOX_PLANE)
        .unwrap()
        .insert("a", &b"{"[..])
        .unwrap();
    txn.commit().unwrap();
    assert_eq!(has(&s), None);
    // And one whose mail was deleted has none.
    let (_d, s, _) = one();
    off(&s);
    delete(&s);
    let done = s.tombstone_project_with("a", false).unwrap();
    assert!(matches!(done, ProjectDelete::Deleted(_)));
}

/// `jo@` on a second domain, so that the deletion is seen to take every mailbox and no domain.
#[test]
fn every_mailbox_goes_and_every_domain_stays() {
    let (_d, s, _) = one();
    mail_sender(&s, "a", "t1", "more.example", false, NOW);
    let more = s.add_mailbox("a", by("t1"), "jo@more.example", None, FREE, NOW);
    more.unwrap().unwrap();
    off(&s);
    delete(&s);
    assert_eq!(s.list_mail_domains("a").unwrap().len(), 2);
    enable(&s);
    assert!(s.list_mailboxes("a").unwrap().unwrap().is_empty());
}
