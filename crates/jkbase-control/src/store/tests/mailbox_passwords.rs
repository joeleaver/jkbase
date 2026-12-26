//! App passwords and setup links: what shuts the client ports and until when, and that a link is
//! taken once.

use super::mailboxes::{FREE, NOW, mbx, two};
use super::*;
use crate::store::test_support::by;

pub(super) const JO: &str = "jo@a.example";

fn step(s: &Store, step: PlaneStep) {
    let seen = s.mailbox_plane("a").unwrap().unwrap();
    s.step_mailbox_plane(&seen, step).unwrap().unwrap();
}

pub(super) fn turned_on(s: &Store) -> String {
    let seen = s.mailbox_plane("a").unwrap().unwrap();
    s.record_mail_vm(&seen).unwrap();
    step(s, PlaneStep::On);
    mbx(s, "a")
}

pub(super) fn jo(s: &Store) -> Mailbox {
    let rows = s.list_mailboxes("a").unwrap().unwrap();
    rows.into_iter().find(|m| m.address == JO).unwrap()
}

pub(super) fn with_jo() -> (tempfile::TempDir, Store, String) {
    let (d, s) = two();
    s.add_mailbox("a", by("t1"), JO, None, FREE, NOW)
        .unwrap()
        .unwrap();
    let a = turned_on(&s);
    (d, s, a)
}

fn give(s: &Store, tag: &str, name: &str) -> Result<Mailbox, MailboxRefusal> {
    let id = jo(s).id;
    let new = NewAppPassword {
        mailbox_id: &id,
        tag,
        name,
    };
    s.add_app_password("a", by("t1"), new, NOW).unwrap()
}

fn revoke(s: &Store, tag: &str) -> Result<Mailbox, MailboxRefusal> {
    s.revoke_app_password("a", by("t1"), JO, tag, NOW).unwrap()
}

pub(super) fn suspend(s: &Store, suspended: bool) {
    let c = MailboxChange {
        suspended: Some(suspended),
        ..Default::default()
    };
    s.change_mailbox("a", by("t1"), JO, &c, FREE, NOW)
        .unwrap()
        .unwrap();
}

#[test]
fn whoever_loses_a_way_in_shuts_the_ports_until_the_vm_has_done_it() {
    type Taking = fn(&Store);
    let takings: [(&str, Taking); 3] = [
        ("revoke", |s| drop(revoke(s, "pw-1").unwrap())),
        ("suspend", |s| suspend(s, true)),
        ("delete", |s| {
            s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
        }),
    ];
    for (what, take) in takings {
        let (_d, s, a) = with_jo();
        give(&s, "pw-1", "phone").unwrap();
        assert!(!s.mail_sign_in_shut(&a).unwrap(), "giving takes nothing");
        let before = jo(&s).revision;
        take(&s);
        let revision = jo(&s).revision;
        assert!(
            revision > before && s.mail_sign_in_shut(&a).unwrap(),
            "{what}"
        );
        // A run that went by the rows from before doesn't count.
        s.mailbox_shut(&a, &jo(&s).id, before).unwrap();
        assert!(s.mail_sign_in_shut(&a).unwrap(), "{what}");
        // Nor does another customer's.
        s.mailbox_shut(&mbx(&s, "b"), &jo(&s).id, revision).unwrap();
        assert!(s.mail_sign_in_shut(&a).unwrap(), "{what}");
        assert!(!s.mail_sign_in_shut(&mbx(&s, "b")).unwrap());
        s.mailbox_shut(&a, &jo(&s).id, revision).unwrap();
        assert!(!s.mail_sign_in_shut(&a).unwrap(), "{what}");
    }
}

#[test]
fn undoing_it_doesnt_open_the_ports_before_the_vm_had_it() {
    let (_d, s, a) = with_jo();
    suspend(&s, true);
    let shut = jo(&s).closing;
    suspend(&s, false);
    assert_eq!(jo(&s).closing, shut);
    assert!(s.mail_sign_in_shut(&a).unwrap());
}

#[test]
fn a_cold_start_shuts_the_ports_only_where_something_was_taken_away() {
    let (_d, s, a) = with_jo();
    give(&s, "pw-1", "phone").unwrap();
    let before = jo(&s);
    s.mail_vm_starts_cold("a").unwrap();
    assert_eq!(jo(&s), before);
    let revoked = revoke(&s, "pw-1").unwrap();
    s.mailbox_shut(&a, &revoked.id, revoked.revision).unwrap();
    assert!(!s.mail_sign_in_shut(&a).unwrap());
    s.mail_vm_starts_cold("b").unwrap();
    assert!(!s.mail_sign_in_shut(&a).unwrap(), "another's VM");
    s.mail_vm_starts_cold("a").unwrap();
    // A run over the VM from before doesn't count.
    s.mailbox_shut(&a, &revoked.id, revoked.revision).unwrap();
    assert!(s.mail_sign_in_shut(&a).unwrap());
    s.mailbox_shut(&a, &revoked.id, jo(&s).revision).unwrap();
    assert!(!s.mail_sign_in_shut(&a).unwrap());
}

#[test]
fn a_revoked_one_stays_revoked() {
    let (_d, s, _) = with_jo();
    give(&s, "pw-1", "phone").unwrap();
    assert_eq!(
        revoke(&s, "pw-2").unwrap_err(),
        MailboxRefusal::NoSuchPassword
    );
    let once = revoke(&s, "pw-1").unwrap();
    assert_eq!(revoke(&s, "pw-1").unwrap(), once, "again changes nothing");
    assert_eq!(once.active_passwords().count(), 0);
    // Nobody else's project.
    let other = s.revoke_app_password("a", by("t2"), JO, "pw-1", NOW);
    assert_eq!(other.unwrap().unwrap_err(), MailboxRefusal::ProjectGone);
}

#[test]
fn a_project_without_approval_can_still_revoke() {
    let (_d, s, _) = with_jo();
    give(&s, "pw-1", "phone").unwrap();
    s.revoke_mail("a", "", NOW).unwrap();
    assert_eq!(
        give(&s, "pw-2", "x").unwrap_err(),
        MailboxRefusal::NotApproved
    );
    revoke(&s, "pw-1").unwrap();
}

/// Approved again within its week, the project would have the link again too.
#[test]
fn a_project_without_approval_can_still_cancel_a_link() {
    let (_d, s, _) = with_jo();
    offer(&s, SECRET, NOW);
    s.revoke_mail("a", "", NOW).unwrap();
    assert!(cancel(&s, NOW));
    assert_eq!(jo(&s).setup, None);
}

#[test]
fn there_are_only_so_many_and_the_ended_ones_dont_pile_up() {
    let (_d, s, _) = with_jo();
    for n in 0..Store::MAX_APP_PASSWORDS {
        give(&s, &format!("pw-{n}"), "phone").unwrap();
    }
    assert_eq!(
        give(&s, "pw-x", "x").unwrap_err(),
        MailboxRefusal::TooManyPasswords
    );
    for n in 0..100 {
        revoke(&s, &format!("pw-{n}")).unwrap();
        give(&s, &format!("pw-{}", n + 20), "phone").unwrap();
    }
    let m = jo(&s);
    assert_eq!(m.active_passwords().count(), 20);
    assert!(m.passwords.len() <= 2 * Store::MAX_APP_PASSWORDS + 1);
}

#[test]
fn a_name_is_one_line_of_what_can_be_seen() {
    let (_d, s, _) = with_jo();
    for bad in ["", "  ", "a\nb", "a\u{202e}b", "a\u{0}", &"x".repeat(65)] {
        let refused = give(&s, "pw-1", bad).unwrap_err();
        assert_eq!(refused, MailboxRefusal::BadPasswordName, "{bad:?}");
    }
    let long = "é".repeat(64);
    give(&s, "pw-1", &format!(" {long} ")).unwrap();
    assert_eq!(jo(&s).passwords[0].name, long);
    // And the log has it.
    let log = s.mailbox_changes("a", 1).unwrap();
    assert!(log[0].detail.contains(&long), "{:?}", log[0]);
}

#[test]
fn only_an_active_mailbox_is_given_one() {
    let (_d, s, _) = with_jo();
    suspend(&s, true);
    assert_eq!(
        give(&s, "pw-1", "x").unwrap_err(),
        MailboxRefusal::Suspended
    );
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    assert_eq!(give(&s, "pw-1", "x").unwrap_err(), MailboxRefusal::Deleted);
}

#[test]
fn a_lost_one_is_told_of_and_shuts_nothing() {
    let (_d, s, a) = with_jo();
    give(&s, "pw-1", "phone").unwrap();
    give(&s, "pw-2", "laptop").unwrap();
    let revision = jo(&s).revision;
    s.app_passwords_lost(&a, &jo(&s).id, &["pw-2", "pw-9"])
        .unwrap();
    let m = jo(&s);
    assert_eq!(m.passwords[1].state, AppPasswordState::Lost);
    assert_eq!(m.active_passwords().count(), 1);
    assert!(m.closing.is_none() && m.revision == revision);
}

const SECRET: &str = "s3cret";

fn offer(s: &Store, secret: &str, now: u64) -> SetupLink {
    let m = s.offer_mailbox_setup("a", by("t1"), JO, secret, now);
    m.unwrap().unwrap().setup.unwrap()
}

#[test]
fn a_link_is_taken_once_even_by_many_at_the_same_moment() {
    let (_d, s, a) = with_jo();
    let before = jo(&s);
    let link = offer(&s, SECRET, NOW);
    assert!(!link.secret_sha256.contains(SECRET));
    assert!(!jo(&s).pending() || jo(&s).revision == before.revision);
    let id = jo(&s).id;
    let start = std::sync::Barrier::new(8);
    let got: usize = std::thread::scope(|scope| {
        let one = || {
            start.wait();
            let spent = s.spend_mailbox_setup(&a, &id, SECRET, NOW + 1).unwrap();
            usize::from(spent.is_some())
        };
        let all: Vec<_> = (0..8).map(|_| scope.spawn(one)).collect();
        all.into_iter().map(|t| t.join().unwrap()).sum()
    });
    assert_eq!(got, 1);
}

#[test]
fn a_link_works_for_its_mailbox_and_its_time_alone() {
    let (_d, s, a) = with_jo();
    let link = offer(&s, SECRET, NOW);
    let id = jo(&s).id;
    let b = mbx(&s, "b");
    let spend = |plane: &str, id: &str, secret: &str, now| {
        s.spend_mailbox_setup(plane, id, secret, now).unwrap()
    };
    assert!(spend(&a, &id, "s3creT", NOW).is_none());
    assert!(spend(&a, &id, "", NOW).is_none());
    assert!(spend(&a, &id, &link.secret_sha256, NOW).is_none());
    assert!(spend(&a, "mb-0", SECRET, NOW).is_none());
    assert!(spend(&b, &id, SECRET, NOW).is_none());
    assert!(spend("", &id, SECRET, NOW).is_none());
    assert!(spend(&a, &id, SECRET, link.expires_unix).is_none());
    step(&s, PlaneStep::Failed("x"));
    assert!(spend(&a, &id, SECRET, NOW).is_none(), "its plane isn't on");
    step(&s, PlaneStep::Starting);
    step(&s, PlaneStep::On);
    let spent = spend(&a, &id, SECRET, link.expires_unix - 1).unwrap();
    assert_eq!((spent.project_id.as_str(), spent.link), ("a", link));
}

#[test]
fn a_newer_link_a_suspension_and_a_deletion_end_it() {
    let (_d, s, a) = with_jo();
    let id = jo(&s).id;
    let works = |secret| s.spend_mailbox_setup(&a, &id, secret, NOW).unwrap();
    offer(&s, "one", NOW);
    offer(&s, "two", NOW);
    assert!(works("one").is_none());
    suspend(&s, true);
    suspend(&s, false);
    assert!(works("two").is_none());
    offer(&s, "three", NOW);
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    s.restore_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    assert!(works("three").is_none());
}

#[test]
fn a_link_comes_back_only_if_nothing_ended_it_since() {
    let (_d, s, a) = with_jo();
    let id = jo(&s).id;
    let spend = |secret| s.spend_mailbox_setup(&a, &id, secret, NOW).unwrap();
    offer(&s, "one", NOW);
    let one = spend("one").unwrap().link;
    assert!(s.unspend_mailbox_setup(&a, &id, &one).unwrap());
    let one = spend("one").unwrap().link;
    // A newer one, itself spent by now.
    offer(&s, "two", NOW);
    spend("two").unwrap();
    assert!(!s.unspend_mailbox_setup(&a, &id, &one).unwrap());
    offer(&s, "three", NOW);
    let three = spend("three").unwrap().link;
    suspend(&s, true);
    assert!(!s.unspend_mailbox_setup(&a, &id, &three).unwrap());
    suspend(&s, false);
    assert!(!s.unspend_mailbox_setup(&a, &id, &three).unwrap());
}

fn cancel(s: &Store, now: u64) -> bool {
    let done = s.cancel_mailbox_setup("a", by("t1"), JO, now);
    done.unwrap().unwrap()
}

#[test]
fn a_cancelled_link_gives_nothing_and_a_new_one_does() {
    let (_d, s, a) = with_jo();
    assert!(!cancel(&s, NOW), "there is none");
    let link = offer(&s, SECRET, NOW);
    let id = jo(&s).id;
    assert_eq!(jo(&s).open_setup(NOW), Some(&link));
    assert_eq!(
        (link.created_unix, jo(&s).open_setup(link.expires_unix)),
        (NOW, None)
    );
    let revision = jo(&s).revision;
    assert!(cancel(&s, NOW) && !cancel(&s, NOW));
    assert!(
        s.spend_mailbox_setup(&a, &id, SECRET, NOW)
            .unwrap()
            .is_none()
    );
    let row = jo(&s);
    assert_eq!(
        (row.open_setup(NOW), row.revision, row.closing),
        (None, revision, None)
    );
    offer(&s, "two", NOW);
    assert!(
        s.spend_mailbox_setup(&a, &id, "two", NOW)
            .unwrap()
            .is_some()
    );
    let old = offer(&s, "three", NOW);
    assert!(!cancel(&s, old.expires_unix), "it had ended by itself");

    let refused = s.cancel_mailbox_setup("a", by("t1"), "no@a.example", NOW);
    assert_eq!(refused.unwrap().unwrap_err(), MailboxRefusal::NotFound);
}

#[test]
fn a_link_cancelled_while_it_is_being_used_doesnt_come_back() {
    let (_d, s, a) = with_jo();
    let id = jo(&s).id;
    offer(&s, SECRET, NOW);
    let spent = s.spend_mailbox_setup(&a, &id, SECRET, NOW).unwrap();
    assert!(!cancel(&s, NOW), "the use was first");
    let link = spent.unwrap().link;
    assert!(!s.unspend_mailbox_setup(&a, &id, &link).unwrap());
    assert_eq!(jo(&s).setup, None);
}

#[test]
fn of_a_cancel_and_a_spend_at_once_one_wins() {
    let (_d, s, a) = with_jo();
    let id = jo(&s).id;
    for n in 0..40 {
        let secret = format!("s{n}");
        offer(&s, &secret, NOW);
        let start = std::sync::Barrier::new(2);
        let (spent, cancelled) = std::thread::scope(|scope| {
            let spend = scope.spawn(|| {
                start.wait();
                s.spend_mailbox_setup(&a, &id, &secret, NOW).unwrap()
            });
            start.wait();
            let cancelled = cancel(&s, NOW);
            (spend.join().unwrap(), cancelled)
        });
        assert_ne!(spent.is_some(), cancelled, "round {n}");
        assert_eq!(jo(&s).setup, None);
    }
}

#[test]
fn a_row_from_before_has_no_way_in_to_close() {
    let (_d, s, _) = with_jo();
    let mut row = serde_json::to_value(jo(&s)).unwrap();
    for new in ["closing", "setup", "setups"] {
        row.as_object_mut().unwrap().remove(new);
    }
    let old: Mailbox = serde_json::from_value(row).unwrap();
    assert_eq!(old, jo(&s));
}
