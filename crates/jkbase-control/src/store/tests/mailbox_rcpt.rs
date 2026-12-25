//! Who gets a message: every answer, and that the app's gate gives none of them.

use super::mailbox_held::{one, to};
use super::mailboxes::{FREE, NOW, ROOM, mbx, spoil, two};
use super::*;
use crate::store::test_support::by;
use jkbase_common::mail_inbound::{InboundReserveResponse, RcptReject};

/// Until its VM has confirmed it.
#[test]
fn a_new_mailbox_waits() {
    let (_d, s) = two();
    let jo = s.add_mailbox("a", by("t1"), "jo@a.example", None, FREE, NOW);
    jo.unwrap().unwrap();
    assert_eq!(ask(&s, "jo@a.example"), MailboxRcpt::TryLater);
}

fn ask(s: &Store, to: &str) -> MailboxRcpt {
    s.mailbox_rcpt(to).unwrap()
}

fn plane(s: &Store, change: impl FnOnce(&mut MailboxPlane)) {
    let mut p = s.mailbox_plane("a").unwrap().unwrap();
    change(&mut p);
    let txn = s.db.begin_write().unwrap();
    // As a newer build would: ours refuses to write an unknown state.
    let row = serde_json::to_vec(&p).unwrap();
    txn.open_table(MAILBOX_PLANE)
        .unwrap()
        .insert("a", row.as_slice())
        .unwrap();
    txn.commit().unwrap();
}

fn row(s: &Store, change: impl FnOnce(&mut Mailbox)) {
    let mut m = s.list_mailboxes("a").unwrap().unwrap().remove(0);
    change(&mut m);
    spoil(s, "jo@a.example", &serde_json::to_vec(&m).unwrap());
}

const UNKNOWN_DOMAIN: MailboxRcpt = MailboxRcpt::Reject(RcptReject::UnknownDomain);
const NO_SUCH: MailboxRcpt = MailboxRcpt::Reject(RcptReject::UnknownRecipient);

#[test]
fn each_of_its_addresses_reaches_the_mailbox() {
    let (_d, s, jo) = one();
    let take = MailboxRcpt::Take {
        project_id: "a".into(),
        tenant_id: "t1".into(),
        mbx_id: mbx(&s, "a"),
        mailbox_id: jo.id,
        address: "jo@a.example".into(),
        room: jo.quota_bytes,
    };
    for to in [
        "jo@a.example",
        "JO@A.EXAMPLE",
        "jo+news@a.example",
        "jo+a+b@a.example",
        "postmaster@a.example",
        "abuse+x@a.example",
    ] {
        assert_eq!(ask(&s, to), take, "{to}");
    }
    for to in ["al@a.example", "+jo@a.example", "jo.@a.example"] {
        let r = ask(&s, to);
        assert!(
            r == MailboxRcpt::NotAMailbox || r == MailboxRcpt::Reject(RcptReject::BadAddress),
            "{to}: {r:?}"
        );
    }
    assert_eq!(ask(&s, "al@a.example"), MailboxRcpt::NotAMailbox);
    assert_eq!(
        ask(&s, "no address"),
        MailboxRcpt::Reject(RcptReject::BadAddress)
    );
    assert_eq!(
        ask(&s, "jo@b.example"),
        MailboxRcpt::NotAMailbox,
        "another customer's"
    );
    assert_eq!(ask(&s, "jo@nobody.example"), UNKNOWN_DOMAIN);
}

#[test]
fn a_domain_that_is_lost_or_a_project_not_approved() {
    let (_d, s, _) = one();
    s.revoke_mail("a", "", NOW).unwrap();
    assert_eq!(ask(&s, "jo@a.example"), UNKNOWN_DOMAIN);
    s.approve_mail("a", "", NOW).unwrap();
    // Approved again isn't running again: that is for the project to ask.
    assert_eq!(ask(&s, "jo@a.example"), MailboxRcpt::TryLater);
    s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap();
    assert!(matches!(ask(&s, "jo@a.example"), MailboxRcpt::Take { .. }));
    s.remove_domain("a.example").unwrap();
    assert_eq!(ask(&s, "jo@a.example"), UNKNOWN_DOMAIN);
}

#[test]
fn room() {
    let (_d, s, jo) = one();
    row(&s, |m| {
        m.used_bytes = 100;
        m.queued_bytes = 20;
    });
    let left = jo.quota_bytes - 120;
    let free = || match ask(&s, "jo@a.example") {
        MailboxRcpt::Take { room, .. } => room,
        MailboxRcpt::Full => 0,
        r => panic!("{r:?}"),
    };
    assert_eq!(free(), left);
    // What is accepted and not delivered counts from its reservation on.
    let to = to(&s, &jo, &["jo@a.example"]);
    for (id, size, then) in [("in_01", 7, left - 7), ("in_02", 100, left - 107)] {
        let r = s.reserve_mailbox_inbound(id, &to, Some(size), NOW).unwrap();
        assert_eq!(r, Some(InboundReserveResponse::Reserved));
        assert_eq!(free(), then);
    }
    for (used, room) in [
        (left - 107, 100),
        (left - 8, 1),
        (left - 7, 0),
        (u64::MAX, 0),
    ] {
        row(&s, |m| m.used_bytes = used);
        assert_eq!(free(), room, "{used}");
    }
}

#[test]
fn states() {
    let (_d, s, _) = one();
    let takes = || matches!(ask(&s, "jo@a.example"), MailboxRcpt::Take { .. });
    let set = |st| row(&s, |m| m.state = st);
    set(MailboxState::Suspended);
    assert!(takes(), "only signing in is suspended");
    set(MailboxState::Deleted);
    assert_eq!(ask(&s, "jo@a.example"), NO_SUCH);
    set(MailboxState::Unknown);
    assert_eq!(ask(&s, "jo@a.example"), MailboxRcpt::TryLater);
    set(MailboxState::Active);
    row(&s, |m| m.refused = true);
    assert_eq!(ask(&s, "jo@a.example"), MailboxRcpt::TryLater);
    row(&s, |m| m.refused = false);
    for (state, up) in [
        (PlaneState::Off, false),
        (PlaneState::Starting, true),
        (PlaneState::On, true),
        (PlaneState::Upgrading, true),
        (PlaneState::Revoked, false),
        (PlaneState::Failed, false),
        (PlaneState::Unknown, false),
    ] {
        plane(&s, |p| p.state = state);
        assert_eq!(takes(), up, "{state:?}");
        if !up {
            assert_eq!(ask(&s, "jo@a.example"), MailboxRcpt::TryLater);
        }
    }
    plane(&s, |p| {
        p.state = PlaneState::On;
        p.shut = true;
    });
    assert_eq!(ask(&s, "jo@a.example"), MailboxRcpt::TryLater);
}

/// A state from a newer build reads as unknown, and a row that can't be read is never a "no".
#[test]
fn what_cannot_be_read_waits() {
    let (_d, s, jo) = one();
    let mut v = serde_json::to_value(&jo).unwrap();
    v["state"] = "migrating".into();
    v["address"] = "al@a.example".into();
    spoil(&s, "al@a.example", v.to_string().as_bytes());
    assert_eq!(ask(&s, "al@a.example"), MailboxRcpt::TryLater);
    spoil(&s, "zz@a.example", b"{");
    assert_eq!(ask(&s, "zz@a.example"), MailboxRcpt::TryLater);
    assert!(matches!(ask(&s, "jo@a.example"), MailboxRcpt::Take { .. }));
}

/// The app's gate, which alone answers while mailboxes are off, goes by the app's own rule, a mailbox
/// or not.
#[test]
fn the_live_gate_is_unchanged() {
    use super::mail_inbound::{all, inbound};
    use jkbase_common::config::MailInboundConfig;
    use jkbase_common::mail_inbound::RcptResponse;
    type Live<'a> = &'a dyn Fn(&str) -> Option<MailInboundConfig>;
    let (_d, s, _) = one();
    s.delete_mailbox("a", by("t1"), "jo@a.example", NOW)
        .unwrap()
        .unwrap();
    let none = |_: &str| None;
    let other = |_: &str| Some(inbound(&["support"]));
    for live in [&none as Live, &other] {
        let r = s.mail_inbound_rcpt("jo@a.example", NOW, live).unwrap();
        assert!(matches!(r, RcptResponse::Reject { .. }), "{r:?}");
    }
    let r = s.mail_inbound_rcpt("jo@a.example", NOW, &all).unwrap();
    assert!(matches!(r, RcptResponse::Accept { .. }), "{r:?}");
}
