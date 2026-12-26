//! Exports: who may begin one and when, and that a row tells of its own export only.

use super::mailbox_passwords::{JO, jo, suspend, with_jo};
use super::mailboxes::{FREE, NOW, mbx};
use super::*;
use crate::store::test_support::by;

type Begun = Result<MailboxExport, ExportRefusal>;

fn begin_as(s: &Store, project: &str, tenant: &str, mailbox: &str, id: &str) -> Begun {
    let new = NewExport {
        project_id: project,
        tenant_id: tenant,
        mailbox_id: mailbox,
        id,
        bucket: "b",
        key: "k",
    };
    s.begin_mailbox_export(new, NOW).unwrap()
}

fn begin(s: &Store, mailbox: &Mailbox, id: &str) -> Begun {
    begin_as(s, "a", "t1", &mailbox.id, id)
}

fn made(s: &Store, m: &Mailbox) {
    s.mailbox_applied(&mbx(s, "a"), &m.id, m.revision, "acc")
        .unwrap();
}

/// Its mail server has the mailbox.
fn with_jo_made() -> (tempfile::TempDir, Store, Mailbox) {
    let (d, s, _) = with_jo();
    made(&s, &jo(&s));
    let m = jo(&s);
    (d, s, m)
}

fn with_al_too(s: &Store) -> Mailbox {
    let al = s.add_mailbox("a", by("t1"), "al@a.example", None, FREE, NOW);
    let al = al.unwrap().unwrap();
    made(s, &al);
    al
}

fn go(s: &Store, e: &MailboxExport, to: ExportState) {
    s.step_mailbox_export(e, |r| r.state = to).unwrap().unwrap();
}

fn last(s: &Store, m: &Mailbox) -> Option<MailboxExport> {
    s.mailbox_export(&mbx(s, "a"), &m.id).unwrap()
}

#[test]
fn only_the_owner_exports_and_only_what_is_the_projects_own() {
    let (_d, s, jo) = with_jo_made();
    let gone = Err(ExportRefusal::Mailbox(MailboxRefusal::ProjectGone));
    assert_eq!(begin_as(&s, "a", "t2", &jo.id, "e1"), gone);
    let not_found = Err(ExportRefusal::Mailbox(MailboxRefusal::NotFound));
    let seen = s.mailbox_plane("b").unwrap().unwrap();
    s.record_mail_vm(&seen).unwrap();
    s.step_mailbox_plane(&seen, PlaneStep::On).unwrap().unwrap();
    assert_eq!(begin_as(&s, "b", "t2", &jo.id, "e1"), not_found);
    assert_eq!(last(&s, &jo), None);
    let e = begin(&s, &jo, "e1").unwrap();
    assert_eq!((e.state, e.address.as_str()), (ExportState::Waiting, JO));
    let log = s.mailbox_changes("a", 1).unwrap().remove(0);
    assert_eq!((log.what.as_str(), log.who.as_str()), ("export", "t1"));
    assert_eq!(log.address, JO);
}

#[test]
fn only_a_mailbox_that_lets_people_in_is_exported() {
    let refused = |s: &Store, m: &Mailbox| match begin(s, m, "e1") {
        Err(ExportRefusal::Mailbox(r)) => r,
        other => panic!("{other:?}"),
    };
    let (_d, s, _) = with_jo();
    assert_eq!(refused(&s, &jo(&s)), MailboxRefusal::NotReady);
    let (_d, s, m) = with_jo_made();
    suspend(&s, true);
    assert_eq!(refused(&s, &m), MailboxRefusal::Suspended);
    suspend(&s, false);
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    assert_eq!(refused(&s, &m), MailboxRefusal::Deleted);
    let (_d, s, m) = with_jo_made();
    s.delete_mail_approval("a").unwrap();
    assert_eq!(refused(&s, &m), MailboxRefusal::NotApproved);
    // As many passwords as there can be are no reason.
    let (_d, s, m) = with_jo_made();
    for n in 0..Store::MAX_APP_PASSWORDS {
        let new = NewAppPassword {
            mailbox_id: &m.id,
            tag: &format!("pw-{n}"),
            name: "x",
        };
        s.add_app_password("a", by("t1"), new, NOW)
            .unwrap()
            .unwrap();
    }
    assert!(begin(&s, &m, "e1").is_ok());
}

#[test]
fn only_a_mail_server_that_serves_is_read() {
    let (_d, s, m) = with_jo_made();
    let seen = s.mailbox_plane("a").unwrap().unwrap();
    s.begin_mail_upgrade(&seen, false, NOW).unwrap();
    let is = begin(&s, &m, "e1");
    assert_eq!(is, Err(ExportRefusal::MailServer(PlaneState::Upgrading)));
}

#[test]
fn one_of_a_mailbox_at_a_time_and_one_of_a_project_waiting() {
    let (_d, s, jo) = with_jo_made();
    let al = with_al_too(&s);
    let first = begin(&s, &jo, "e1").unwrap();
    let open = |is| Err(ExportRefusal::Open(is));
    assert_eq!(begin(&s, &jo, "e2"), open(ExportState::Waiting));
    let waits = Err(ExportRefusal::AnotherWaits(JO.into()));
    assert_eq!(begin(&s, &al, "e2"), waits);
    go(&s, &first, ExportState::Running);
    assert_eq!(begin(&s, &jo, "e2"), open(ExportState::Running));
    let second = begin(&s, &al, "e2").unwrap();
    // Once they are over, however they ended, there may be more.
    go(&s, &first, ExportState::Done);
    go(&s, &second, ExportState::Failed);
    for (m, id) in [(&jo, "e3"), (&al, "e4")] {
        go(&s, &begin(&s, m, id).unwrap(), ExportState::Running);
    }
}

#[test]
fn a_late_word_about_an_older_export_changes_nothing() {
    let (_d, s, jo) = with_jo_made();
    let old = begin(&s, &jo, "e1").unwrap();
    go(&s, &old, ExportState::Failed);
    let new = begin(&s, &jo, "e2").unwrap();
    let late = s.step_mailbox_export(&old, |r| r.state = ExportState::Done);
    assert_eq!(late.unwrap(), None);
    assert_eq!(last(&s, &jo), Some(new));
}

#[test]
fn what_is_left_to_do_is_found_after_a_restart() {
    let (_d, s, jo) = with_jo_made();
    let unsettled = || {
        let all = s.unsettled_mailbox_exports().unwrap();
        all.into_iter().map(|e| e.id).collect::<Vec<_>>()
    };
    assert!(unsettled().is_empty());
    let e = begin(&s, &jo, "e1").unwrap();
    for (state, left) in [
        (ExportState::Waiting, true),
        (ExportState::Running, true),
        (ExportState::Failed, false),
        (ExportState::Done, true),
    ] {
        go(&s, &e, state);
        assert_eq!(!unsettled().is_empty(), left, "{state:?}");
    }
    s.step_mailbox_export(&e, |r| r.noticed = Some(false))
        .unwrap();
    assert!(unsettled().is_empty());
}

#[test]
fn an_export_goes_with_its_mailbox_and_with_the_plane() {
    let (_d, s, jo) = with_jo_made();
    let al = with_al_too(&s);
    let plane = mbx(&s, "a");
    for (m, id) in [(&jo, "e1"), (&al, "e2")] {
        go(&s, &begin(&s, m, id).unwrap(), ExportState::Done);
    }
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    let due = NOW + Store::MAILBOX_KEPT_SECS;
    let purged = s.purge_mailbox(&plane, &jo.id, due).unwrap();
    assert_eq!(purged, MailboxPurge::Done);
    assert_eq!(last(&s, &jo), None);
    let al_has = || s.mailbox_export(&plane, &al.id).unwrap();
    let of_al = al_has().unwrap();
    s.delete_mailbox_plane("a", NOW).unwrap();
    assert_eq!(al_has(), None);
    let late = s.step_mailbox_export(&of_al, |r| r.noticed = Some(true));
    assert_eq!((late.unwrap(), al_has()), (None, None));
}

/// A state of a newer build is none that this one goes on with.
#[test]
fn a_newer_builds_state_is_left_alone() {
    let e = serde_json::from_str::<ExportState>("\"paused\"").unwrap();
    assert_eq!(e, ExportState::Unknown);
    let (_d, s, jo) = with_jo_made();
    let first = begin(&s, &jo, "e1").unwrap();
    go(&s, &first, ExportState::Unknown);
    assert!(s.unsettled_mailbox_exports().unwrap().is_empty());
}
