//! The `personal` stream's gate: who may write as what, its own caps, and that the app's mail and
//! people's mail don't touch each other.

use super::mail_send::{NOW, SUFFIX, authorize, code, ok, provision, req, sender};
use super::mailboxes::mbx;
use super::mailboxes::{FREE, ROOM};
use super::*;
use crate::store::test_support::by;
use jkbase_common::mail_edge::{
    AuthorizeResponse, CheckResponse, MAX_PERSONAL_MESSAGE_BYTES, RefusalCode, Stream,
};

pub(super) const JO: &str = "jo@a.example";
pub(super) const X: &str = "x@d.example";
pub(super) const Y: &str = "y@d.example";
pub(super) const DAY: u64 = 86_400;
const DENIED: RefusalCode = RefusalCode::FromNotAllowed;

/// Project `a` of t1 on `a.example` with the mailboxes jo and al, ready to send on every stream.
/// Returns the app's mail key.
pub(super) fn ready() -> (tempfile::TempDir, Store, String) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("c.redb")).unwrap();
    let key = sender(&s, "a", "t1", "a.example");
    let PlaneEnable::Enabled(_) = s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap() else {
        panic!("not enabled");
    };
    for m in [JO, "al@a.example"] {
        s.add_mailbox("a", by("t1"), m, None, FREE, NOW)
            .unwrap()
            .unwrap();
    }
    streams(&s, &Stream::ALL);
    (dir, s, key)
}

fn streams(s: &Store, streams: &[Stream]) {
    let mut p = s.get_mail_provisioned(&mail_id(s)).unwrap().unwrap();
    p.streams = streams.to_vec();
    p.provider_paused = streams.iter().map(|s| (*s, false)).collect();
    s.put_mail_provisioned(&p).unwrap();
}

pub(super) fn mail_id(s: &Store) -> String {
    s.get_mail_outbound("a").unwrap().unwrap().mail_id
}

fn message<'a>(from: &'a str, recipients: &'a [String]) -> PersonalSend<'a> {
    PersonalSend {
        project_id: "a",
        tenant_id: "t1",
        mail_from: from,
        from,
        sender: None,
        recipients,
        size: 1000,
    }
}

fn gate(s: &Store, m: &PersonalSend, now: u64) -> AuthorizeResponse {
    s.authorize_personal_send(m, SUFFIX, &mut |_| true, now)
        .unwrap()
}

pub(super) fn write(s: &Store, from: &str, to: &[&str], now: u64) -> AuthorizeResponse {
    let to: Vec<String> = to.iter().map(|r| r.to_string()).collect();
    gate(s, &message(from, &to), now)
}

pub(super) fn change(s: &Store, address: &str, c: MailboxChange) {
    let r = s.change_mailbox("a", by("t1"), address, &c, FREE, NOW);
    r.unwrap().unwrap();
}

pub(super) fn alias(add: &[&str], remove: &[&str]) -> MailboxChange {
    let own = |v: &[&str]| v.iter().map(|a| a.to_string()).collect();
    MailboxChange {
        add_aliases: own(add),
        remove_aliases: own(remove),
        ..Default::default()
    }
}

pub(super) fn suspend(on: bool) -> MailboxChange {
    MailboxChange {
        suspended: Some(on),
        ..Default::default()
    }
}

fn check(s: &Store, id: &str, now: u64) -> CheckResponse {
    s.check_mail_send(id, SUFFIX, now).unwrap()
}

fn proceeds(s: &Store, id: &str) -> bool {
    matches!(check(s, id, NOW), CheckResponse::Proceed { .. })
}

fn recipients(from: usize, n: usize) -> Vec<String> {
    (from..from + n)
        .map(|i| format!("u{i}@d.example"))
        .collect()
}

#[test]
fn a_mailbox_writes_as_its_own_addresses_and_no_other() {
    let (_d, s, _) = ready();
    sender(&s, "b", "t2", "b.example");
    change(&s, JO, alias(&["sales@a.example"], &[]));
    for from in [
        JO,
        "Jo@A.Example",
        "sales@a.example",
        "postmaster@a.example",
    ] {
        let a = ok(write(&s, from, &[X, Y, "X@D.example"], NOW));
        let r = s.get_mail_send(&a.send_id).unwrap().unwrap();
        assert_eq!(r.from, from.to_lowercase());
        assert_eq!((r.stream, r.recipients.len()), (Stream::Personal, 2));
        let jo = s.list_mailboxes("a").unwrap().unwrap();
        let jo = jo.into_iter().find(|m| m.address == JO).unwrap();
        assert_eq!(r.mailbox, Some(jo.id));
        assert_eq!(a.provider_tenant, format!("prj-{}-ps", mail_id(&s)));
        assert_eq!(a.configuration_set, a.provider_tenant);
        assert_eq!(a.unsubscribe, None);
    }
    for from in [
        "no@a.example",
        "jo+tag@a.example",
        "jo@sub.a.example",
        "jo@b.example",
        "jo@d.example",
        "jo@m.jkbase.test",
        "",
        "jo",
    ] {
        assert_eq!(code(write(&s, from, &[X], NOW)), DENIED, "{from:?}");
    }
}

#[test]
fn every_name_of_the_sender_is_the_same() {
    let (_d, s, _) = ready();
    let to = [X.to_string()];
    let ask = |mail_from, sender| {
        let m = PersonalSend {
            mail_from,
            sender,
            ..message(JO, &to)
        };
        gate(&s, &m, NOW)
    };
    ok(ask(JO, None));
    ok(ask("JO@a.example", Some("jo@A.example")));
    // A colleague's address is as good as any in the list, but not beside another.
    assert_eq!(code(ask("al@a.example", None)), DENIED);
    assert_eq!(code(ask(JO, Some("al@a.example"))), DENIED);
    assert_eq!(code(ask("", None)), DENIED, "an empty envelope sender");
}

/// An alias stays in the table when its domain goes.
#[test]
fn an_address_counts_only_while_its_domain_is_verified_and_bound() {
    let (_d, s, _) = ready();
    let two = "jo@two.example";
    crate::store::test_support::mail_sender(&s, "a", "t1", "two.example", false, NOW);
    change(&s, JO, alias(&[two], &[]));
    assert_eq!(
        code(write(&s, two, &[X], NOW)),
        RefusalCode::StreamUnavailable,
        "no identity yet"
    );
    let md = s.get_mail_domain("two.example").unwrap().unwrap();
    provision(&s, "a", "two.example", &md.dom_id);
    streams(&s, &Stream::ALL);
    let queued = ok(write(&s, two, &[X], NOW)).send_id;
    assert!(proceeds(&s, &queued));
    // The binding goes, the mail domain's row still there.
    s.remove_domain("two.example").unwrap();
    let listed = s.list_mailboxes("a").unwrap().unwrap();
    assert!(listed.iter().any(|m| m.aliases.iter().any(|a| a == two)));
    assert_eq!(code(write(&s, two, &[X], NOW)), DENIED);
    assert!(matches!(
        check(&s, &queued, NOW),
        CheckResponse::Drop { .. }
    ));
    ok(write(&s, JO, &[X], NOW));
    // The mail domain goes, its name still bound.
    s.remove_mail_domain("a", "a.example").unwrap();
    assert_eq!(code(write(&s, JO, &[X], NOW)), DENIED);
}

#[test]
fn only_an_active_mailbox_of_a_plane_that_is_on() {
    let (_d, s, _) = ready();
    let queued = ok(write(&s, JO, &[X], NOW)).send_id;
    change(&s, JO, suspend(true));
    assert_eq!(code(write(&s, JO, &[X], NOW)), DENIED);
    assert!(!proceeds(&s, &queued), "as with a revoked key");
    change(&s, JO, suspend(false));
    assert!(proceeds(&s, &queued));
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    assert_eq!(code(write(&s, JO, &[X], NOW)), DENIED);
    assert!(!proceeds(&s, &queued));
    ok(write(&s, "al@a.example", &[X], NOW));

    let put = |p: &MailboxPlane| {
        let txn = s.db.begin_write().unwrap();
        let row = serde_json::to_vec(p).unwrap();
        txn.open_table(MAILBOX_PLANE)
            .unwrap()
            .insert("a", row.as_slice())
            .unwrap();
        txn.commit().unwrap();
    };
    let plane = |state| {
        let mut p = s.mailbox_plane("a").unwrap().unwrap();
        p.state = state;
        put(&p);
        write(&s, "al@a.example", &[X], NOW)
    };
    let accepted = ok(plane(PlaneState::On)).send_id;
    ok(plane(PlaneState::Starting));
    // `Upgrading` too: a version put back would send the letter again.
    for off in [
        PlaneState::Off,
        PlaneState::Revoked,
        PlaneState::Failed,
        PlaneState::Upgrading,
    ] {
        assert_eq!(code(plane(off)), RefusalCode::StreamUnavailable, "{off:?}");
        assert!(proceeds(&s, &accepted), "a letter once accepted goes");
    }
    // Failed or revoked in the middle of an upgrade and started again: the unproven version may run
    // until it is stopped.
    let mut p = s.mailbox_plane("a").unwrap().unwrap();
    for (step, takes) in [("trying", false), ("back", false), ("went_back", true)] {
        let upgrade = serde_json::json!({"step": step, "begun_unix": NOW});
        p.upgrade = Some(serde_json::from_value(upgrade).unwrap());
        put(&p);
        let wrote = plane(PlaneState::Starting);
        match takes {
            true => drop(ok(wrote)),
            false => assert_eq!(code(wrote), RefusalCode::StreamUnavailable, "{step}"),
        }
    }
    // A restored disk's queue holds what was sent long ago, until it is through.
    for (through, takes) in [(None, false), (Some(NOW), true)] {
        let restore =
            serde_json::json!({"restored_at": 1, "taken_unix": 1, "through_unix": through});
        p.restore = Some(serde_json::from_value(restore).unwrap());
        put(&p);
        let wrote = plane(PlaneState::Starting);
        match takes {
            true => drop(ok(wrote)),
            false => assert_eq!(code(wrote), RefusalCode::StreamUnavailable),
        }
    }
}

/// Mail waiting in the spool stays the mailbox's that wrote it.
#[test]
fn an_address_that_moved_to_a_colleague_takes_no_mail_along() {
    let (_d, s, _) = ready();
    change(&s, JO, alias(&["sales@a.example"], &[]));
    let queued = ok(write(&s, "sales@a.example", &[X], NOW)).send_id;
    change(&s, JO, alias(&[], &["sales@a.example"]));
    change(&s, "al@a.example", alias(&["sales@a.example"], &[]));
    assert!(matches!(
        check(&s, &queued, NOW),
        CheckResponse::Drop { .. }
    ));
    let theirs = ok(write(&s, "sales@a.example", &[X], NOW)).send_id;
    assert!(proceeds(&s, &theirs));
}

#[test]
fn a_mailbox_row_that_cannot_be_read_is_no_answer() {
    let (_d, s, _) = ready();
    super::mailboxes::spoil(&s, "al@a.example", b"{");
    ok(write(&s, JO, &[X], NOW));
    let to = [X.to_string()];
    let m = message("al@a.example", &to);
    let r = s.authorize_personal_send(&m, SUFFIX, &mut |_| true, NOW);
    assert!(r.is_err(), "it may be the one: try again, not no");
}

#[test]
fn approval_owner_and_pauses() {
    let (_d, s, key) = ready();
    let app = || authorize(&s, &req(&key, "app@a.example", &[X]));
    let to = [X.to_string()];
    let stranger = PersonalSend {
        tenant_id: "t2",
        ..message(JO, &to)
    };
    assert_eq!(code(gate(&s, &stranger, NOW)), RefusalCode::NotApproved);
    let nobody = PersonalSend {
        project_id: "nope",
        ..message(JO, &to)
    };
    assert_eq!(code(gate(&s, &nobody, NOW)), RefusalCode::NotApproved);

    let queued = ok(write(&s, JO, &[X], NOW)).send_id;
    let refused = |want| assert_eq!(code(write(&s, JO, &[X], NOW)), want);
    s.pause_mail_outbound("a", Some(Stream::Personal), "", NOW)
        .unwrap();
    refused(RefusalCode::Paused);
    assert!(matches!(
        check(&s, &queued, NOW),
        CheckResponse::Hold { .. }
    ));
    ok(app());
    s.unpause_mail_outbound("a", Some(Stream::Personal), NOW)
        .unwrap();
    // The app's stream doesn't stop people's mail; the project and the platform do.
    s.pause_mail_outbound("a", Some(Stream::Transactional), "", NOW)
        .unwrap();
    ok(write(&s, JO, &[X], NOW));
    assert_eq!(code(app()), RefusalCode::Paused);
    s.pause_mail_outbound("a", None, "", NOW).unwrap();
    refused(RefusalCode::Paused);
    s.unpause_mail_outbound("a", None, NOW).unwrap();
    s.set_global_mail_pause(true, "", NOW).unwrap();
    refused(RefusalCode::Paused);
    s.set_global_mail_pause(false, "", NOW).unwrap();
    ok(write(&s, JO, &[X], NOW));
    s.revoke_mail("a", "", NOW).unwrap();
    refused(RefusalCode::NotApproved);
    assert!(matches!(
        check(&s, &queued, NOW),
        CheckResponse::Drop { .. }
    ));
}

#[test]
fn nothing_is_sent_before_the_provider_has_the_stream() {
    let (_d, s, _) = ready();
    streams(&s, &crate::mail::provision::PROVISIONED_STREAMS);
    assert_eq!(
        code(write(&s, JO, &[X], NOW)),
        RefusalCode::StreamUnavailable
    );
}

/// Asked for and not yet verified, or verified with another key than it signs with now: the
/// provider would refuse for good, so letters wait. App mail goes meanwhile.
#[test]
fn a_letter_waits_until_its_domain_is_verified() {
    let (_d, s, key) = ready();
    let queued = ok(write(&s, JO, &[X], NOW)).send_id;
    let had = s.get_mail_provisioned(&mail_id(&s)).unwrap().unwrap();
    type Change = fn(&mut MailProvisioned);
    let changes: [(&str, Change); 4] = [
        ("a row of a build from before", |p| p.personal = None),
        ("not verified yet", |p| {
            let id = p.personal.as_mut().unwrap().identities.get_mut("a.example");
            id.unwrap().verified_spki_b64 = None;
        }),
        ("signs with another key now", |p| {
            p.identities.get_mut("a.example").unwrap().public_spki_b64 = "next".into();
        }),
        ("the domain was removed and added again", |p| {
            let id = p.personal.as_mut().unwrap().identities.get_mut("a.example");
            id.unwrap().dom_id = "old".into();
        }),
    ];
    for (what, change) in changes {
        let mut p = had.clone();
        change(&mut p);
        s.put_mail_provisioned(&p).unwrap();
        let r = code(write(&s, JO, &[X], NOW));
        assert_eq!(r, RefusalCode::StreamUnavailable, "{what}");
        assert!(
            matches!(check(&s, &queued, NOW), CheckResponse::Hold { .. }),
            "{what}"
        );
        ok(authorize(&s, &req(&key, "app@a.example", &[X])));
    }
    s.put_mail_provisioned(&had).unwrap();
    ok(write(&s, JO, &[X], NOW));
}

/// An app can't get onto the stream, whatever it or the edge says.
#[test]
fn an_app_cannot_ask_for_the_stream() {
    let (_d, s, key) = ready();
    let mut r = req(&key, JO, &[X]);
    r.stream = Stream::Personal;
    assert_eq!(code(authorize(&s, &r)), RefusalCode::StreamUnavailable);
    r.list = Some("news".into());
    assert_eq!(code(authorize(&s, &r)), RefusalCode::StreamUnavailable);
    assert!(s.list_mail_sends("a", 9, false).unwrap().is_empty());
}

/// A key isn't let in on the strength of a stream it can't use.
#[test]
fn a_key_is_admitted_for_the_apps_streams_only() {
    let (_d, s, key) = ready();
    assert!(s.mail_key_sender(&key).unwrap().is_some());
    for stream in [Stream::Transactional, Stream::Marketing] {
        s.pause_mail_outbound("a", Some(stream), "", NOW).unwrap();
    }
    assert!(s.mail_key_sender(&key).unwrap().is_none());
}

#[test]
fn recipients_and_size_at_their_edges() {
    let (_d, s, _) = ready();
    let many = recipients(0, 51);
    ok(gate(&s, &message(JO, &many[..50]), NOW));
    let bad = RefusalCode::BadRecipients;
    assert_eq!(code(gate(&s, &message(JO, &many), NOW)), bad);
    assert_eq!(code(write(&s, JO, &[], NOW)), bad);
    assert_eq!(code(write(&s, JO, &[X, "nope"], NOW)), bad);
    let to = [X.to_string()];
    let sized = |size| {
        let m = PersonalSend {
            size,
            ..message(JO, &to)
        };
        gate(&s, &m, NOW)
    };
    ok(sized(MAX_PERSONAL_MESSAGE_BYTES));
    let large = RefusalCode::TooLarge;
    assert_eq!(code(sized(MAX_PERSONAL_MESSAGE_BYTES + 1)), large);
    assert_eq!(code(sized(0)), large);
}

/// 200 recipients a day of its own, and a warm-up of its own from its first message.
#[test]
fn the_daily_cap_is_the_streams_own() {
    let (_d, s, key) = ready();
    let mut q = s.get_quota("a").unwrap();
    q.mail_sent_per_day = 1000;
    s.set_quota("a", &q).unwrap();
    // Long after the project was approved: the app's cap has grown, this one hasn't begun.
    let later = NOW + 30 * DAY;
    let fill = |now| {
        let mut sent = 0;
        while let AuthorizeResponse::Authorized(_) =
            gate(&s, &message(JO, &recipients(sent, 50)), now)
        {
            sent += 50;
        }
        sent
    };
    assert_eq!(fill(later), 200);
    assert_eq!(code(write(&s, JO, &[X], later)), RefusalCode::RateLimited);
    let reserved = |stream| s.mail_window_counts(&mail_id(&s), stream, later).unwrap().1;
    assert_eq!(reserved(Stream::Personal), 200);
    assert_eq!(reserved(Stream::Transactional), 0);
    ok(super::mail_send::authorize_at(
        &s,
        &req(&key, "app@a.example", &[X]),
        later,
    ));
    assert_eq!(reserved(Stream::Transactional), 1);
    assert_eq!(reserved(Stream::Personal), 200);
    assert_eq!(fill(later + 7 * DAY), 400);
    let o = s.get_mail_outbound("a").unwrap().unwrap();
    assert_eq!(o.personal_warmup_start, Some(later), "set once");
    assert_eq!(o.warmup_start, NOW, "the app's own clock");
    // The admin's ceiling holds for each.
    q.mail_sent_per_day = 50;
    s.set_quota("a", &q).unwrap();
    assert_eq!(fill(later + 60 * DAY), 50);
}

#[test]
fn the_burst_is_the_streams_own_and_a_refusal_writes_nothing() {
    let (_d, s, _) = ready();
    let mut asked = Vec::new();
    let to = [X.to_string()];
    let mut burst = |who: &str| {
        asked.push(who.to_string());
        false
    };
    let r = s
        .authorize_personal_send(&message(JO, &to), SUFFIX, &mut burst, NOW)
        .unwrap();
    assert_eq!(code(r), RefusalCode::RateLimited);
    assert_eq!(asked, [format!("prj-{}-ps", mail_id(&s))]);
    let o = s.get_mail_outbound("a").unwrap().unwrap();
    assert_eq!(o.personal_warmup_start, None);
    let counts = s.mail_window_counts(&mail_id(&s), Stream::Personal, NOW);
    assert_eq!(counts.unwrap().1, 0);
    assert!(s.list_mail_sends("a", 9, false).unwrap().is_empty());
}

/// Rows of the other streams are written as before this one: an older build still reads them.
#[test]
fn other_streams_rows_name_nothing_new() {
    let (_d, s, key) = ready();
    let a = ok(authorize(&s, &req(&key, "app@a.example", &[X])));
    let txn = s.db.begin_read().unwrap();
    let day = format!("{}:{:010}", mail_id(&s), NOW / DAY);
    for (table, key) in [
        (MAIL_SENDS, a.send_id.as_str()),
        (MAIL_DAILY, day.as_str()),
        (MAIL_OUTBOUND, "a"),
    ] {
        let t = txn.open_table(table).unwrap();
        let row = String::from_utf8(t.get(key).unwrap().unwrap().value().to_vec()).unwrap();
        for new in ["personal", "mailbox"] {
            assert!(!row.contains(new), "{row}");
        }
    }
}

/// What a later build writes, as this one must read it.
#[test]
fn a_later_builds_rows_can_be_read() {
    let day = r#"{"reserved":1,"personal_reserved":2,"streams":{"personal":{"sent":3,"hard_bounces":0,"complaints":0}}}"#;
    let mut day: MailDay = serde_json::from_str(day).unwrap();
    assert_eq!(day.streams[&Stream::Personal].sent, 3);
    assert_eq!(*day.reserved_mut(Stream::Personal), 2);
    assert_eq!(*day.reserved_mut(Stream::Marketing), 1);
    let p: MailProvisioned =
        serde_json::from_str(r#"{"mail_id":"m","project_id":"a","streams":["personal"]}"#).unwrap();
    assert_eq!(p.streams, [Stream::Personal]);
}

#[test]
fn a_deleted_projects_mailboxes_send_nothing() {
    let (_d, s, _) = ready();
    let queued = ok(write(&s, JO, &[X], NOW)).send_id;
    assert!(!mbx(&s, "a").is_empty());
    s.delete_mail_outbound("a").unwrap();
    assert_eq!(code(write(&s, JO, &[X], NOW)), RefusalCode::NotApproved);
    assert!(matches!(
        check(&s, &queued, NOW),
        CheckResponse::Drop { .. }
    ));
}

/// A verified domain above a removed one doesn't keep its aliases sending.
#[test]
fn a_parent_domain_does_not_stand_in_for_a_removed_one() {
    let (_d, s, _) = ready();
    let sub = "jo@team.a.example";
    crate::store::test_support::mail_sender(&s, "a", "t1", "team.a.example", false, NOW);
    let md = s.get_mail_domain("team.a.example").unwrap().unwrap();
    provision(&s, "a", "team.a.example", &md.dom_id);
    streams(&s, &Stream::ALL);
    change(&s, JO, alias(&[sub], &[]));
    ok(write(&s, sub, &[X], NOW));
    s.remove_mail_domain("a", "team.a.example").unwrap();
    assert_eq!(code(write(&s, sub, &[X], NOW)), DENIED);
}
