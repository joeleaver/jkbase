//! Managed mailboxes: the rules at their edges, repeats, refusals, and one customer against
//! another.

use super::*;
use crate::store::test_support::{by, mail_sender};
use jkbase_common::storage::StorageInUse;

pub(super) const NOW: u64 = 1_000_000;
/// Nothing else in the project.
pub(super) const FREE: StorageInUse = StorageInUse {
    mail_disk: 0,
    elsewhere: 0,
};
/// A budget nobody reaches.
pub(super) const ROOM: u64 = 1 << 20;
const DAY: u64 = 24 * 3600;
const GIB: u64 = 1 << 30;

/// Project `a` of t1 with mailboxes on `a.example`; `b` of t2 with `b.example`.
pub(super) fn two() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("c.redb")).unwrap();
    for (p, t, d) in [("a", "t1", "a.example"), ("b", "t2", "b.example")] {
        mail_sender(&s, p, t, d, false, NOW);
        let PlaneEnable::Enabled(_) = s.enable_mailboxes(p, t, ROOM, NOW).unwrap() else {
            panic!("not enabled");
        };
    }
    (dir, s)
}

pub(super) fn mbx(s: &Store, project: &str) -> String {
    s.mailbox_plane(project).unwrap().unwrap().mbx_id
}

fn add(s: &Store, address: &str) -> Refused {
    s.add_mailbox("a", by("t1"), address, None, FREE, NOW)
        .unwrap()
}

type Refused = std::result::Result<Mailbox, MailboxRefusal>;

fn change(s: &Store, address: &str, c: MailboxChange) -> Refused {
    s.change_mailbox("a", by("t1"), address, &c, FREE, NOW)
        .unwrap()
}

fn plus(alias: &str) -> MailboxChange {
    MailboxChange {
        add_aliases: vec![alias.into()],
        ..Default::default()
    }
}

fn minus(alias: &str) -> MailboxChange {
    MailboxChange {
        remove_aliases: vec![alias.into()],
        ..Default::default()
    }
}

fn delete(s: &Store, address: &str, now: u64) -> Refused {
    s.delete_mailbox("a", by("t1"), address, now).unwrap()
}

fn restore(s: &Store, address: &str, now: u64) -> Refused {
    s.restore_mailbox("a", by("t1"), address, now).unwrap()
}

fn list(s: &Store) -> Vec<Mailbox> {
    s.list_mailboxes("a").unwrap().unwrap()
}

/// Give `a` a second verified mail domain.
fn second_domain(s: &Store) {
    mail_sender(s, "a", "t1", "two.example", false, NOW);
}

#[test]
fn enabling_needs_the_operators_approval_and_repeats_do_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("c.redb")).unwrap();
    let go = |t| s.enable_mailboxes("a", t, ROOM, NOW).unwrap();
    let no = PlaneEnable::Refused;
    assert_eq!(go("t1"), no(EnableRefusal::ProjectGone));
    mail_sender(&s, "a", "t1", "a.example", false, NOW);
    assert_eq!(go("t2"), no(EnableRefusal::ProjectGone));
    s.revoke_mail("a", "", NOW).unwrap();
    assert_eq!(go("t1"), no(EnableRefusal::NotApproved));
    assert_eq!(add(&s, "jo@a.example"), Err(MailboxRefusal::NotApproved));
    s.approve_mail("a", "", NOW).unwrap();
    assert_eq!(add(&s, "jo@a.example"), Err(MailboxRefusal::NotEnabled));
    assert_eq!(s.list_mailboxes("a").unwrap(), None);
    let PlaneEnable::Enabled(p) = go("t1") else {
        panic!("not enabled");
    };
    assert_eq!(p.state, PlaneState::Starting);
    assert_eq!(go("t1"), PlaneEnable::Already(p));
    assert_eq!(list(&s), []);
    assert_eq!(s.mailbox_changes("a", 9).unwrap().len(), 1);
}

#[test]
fn a_mailbox_and_its_roles() {
    let (_d, s) = two();
    let jo = add(&s, "Jo@A.Example").unwrap();
    assert_eq!(jo.address, "jo@a.example");
    assert_eq!(jo.aliases, ["postmaster@a.example", "abuse@a.example"]);
    assert_eq!(jo.quota_bytes, Store::DEFAULT_MAILBOX_QUOTA);
    assert!(jo.pending() && jo.vm_account_id.is_none());
    // Again: the same one, nothing written.
    assert_eq!(add(&s, "jo@a.example").unwrap(), jo);
    let again = |q| s.add_mailbox("a", by("t1"), "jo@a.example", Some(q), FREE, NOW);
    assert_eq!(again(jo.quota_bytes).unwrap(), Ok(jo.clone()));
    assert_eq!(again(3 * GIB).unwrap(), Err(MailboxRefusal::Exists));
    let al = add(&s, "al@a.example").unwrap();
    assert!(al.aliases.is_empty(), "the roles have a holder");
    assert_ne!(al.id, jo.id);
    assert_eq!(list(&s).len(), 2);
}

#[test]
fn addresses_a_mailbox_cannot_have() {
    let (_d, s) = two();
    for bad in [
        "",
        "a.example",
        "@a.example",
        "jo@",
        "jo+x@a.example",
        "jo x@a.example",
        "\"j o\"@a.example",
        "jo|x@a.example",
        "jo/x@a.example",
        "jö@a.example",
        "postmaster@a.example",
        "ABUSE@a.example",
    ] {
        let r = add(&s, bad);
        assert!(
            matches!(r, Err(MailboxRefusal::BadAddress(_))),
            "{bad}: {r:?}"
        );
    }
    add(&s, "jo@a.example").unwrap();
    let r = change(&s, "jo@a.example", plus("x+y@a.example"));
    assert!(matches!(r, Err(MailboxRefusal::BadAddress(_))));
}

/// Another customer's address: refused, and with nothing that says it exists.
#[test]
fn one_customer_cannot_see_claim_or_change_anothers() {
    let (_d, s) = two();
    let his = s
        .add_mailbox("b", by("t2"), "jo@b.example", None, FREE, NOW)
        .unwrap();
    his.clone().unwrap();
    let not_ours = |d: &str| Err(MailboxRefusal::NotOurDomain(d.into()));
    assert_eq!(add(&s, "jo@b.example"), not_ours("b.example"));
    assert_eq!(add(&s, "no@b.example"), not_ours("b.example"));
    assert_eq!(add(&s, "jo@nobody.example"), not_ours("nobody.example"));
    add(&s, "jo@a.example").unwrap();
    for alias in ["jo@b.example", "postmaster@b.example"] {
        assert_eq!(
            change(&s, "jo@a.example", plus(alias)),
            not_ours("b.example")
        );
    }
    // By its address, from project a.
    let c = plus("x@a.example");
    assert_eq!(change(&s, "jo@b.example", c), Err(MailboxRefusal::NotFound));
    assert_eq!(
        delete(&s, "jo@b.example", NOW),
        Err(MailboxRefusal::NotFound)
    );
    assert_eq!(
        restore(&s, "jo@b.example", NOW),
        Err(MailboxRefusal::NotFound)
    );
    // And in b's name.
    let gone = Err(MailboxRefusal::ProjectGone);
    assert_eq!(
        s.add_mailbox("b", by("t1"), "x@b.example", None, FREE, NOW)
            .unwrap(),
        gone
    );
    assert_eq!(
        s.delete_mailbox("b", by("t1"), "jo@b.example", NOW)
            .unwrap(),
        gone
    );
    assert_eq!(s.list_mailboxes("b").unwrap(), Some(vec![his.unwrap()]));
    assert!(list(&s).iter().all(|m| m.address.ends_with("@a.example")));
}

#[test]
fn a_domain_must_be_verified_and_still_the_projects() {
    let (_d, s) = two();
    add(&s, "jo@a.example").unwrap();
    s.remove_domain("a.example").unwrap();
    let r = Err(MailboxRefusal::NotOurDomain("a.example".into()));
    assert_eq!(add(&s, "al@a.example"), r);
    assert_eq!(change(&s, "jo@a.example", plus("x@a.example")), r);
    // What was there can still be deleted, roles and all.
    delete(&s, "jo@a.example", NOW).unwrap();
}

#[test]
fn how_many_mailboxes() {
    let (_d, s) = two();
    s.set_max_mailboxes("a", 2, NOW).unwrap().unwrap();
    for n in ["m0", "m1"] {
        add(&s, &format!("{n}@a.example")).unwrap();
    }
    assert_eq!(add(&s, "m2@a.example"), Err(MailboxRefusal::TooMany(2)));
    add(&s, "m0@a.example").expect("one that is there");
    // Deleting makes room, but not without end: a deleted one is still on the disk.
    delete(&s, "m1@a.example", NOW).unwrap();
    add(&s, "m2@a.example").unwrap();
    assert_eq!(
        restore(&s, "m1@a.example", NOW),
        Err(MailboxRefusal::TooMany(2))
    );
    delete(&s, "m2@a.example", NOW).unwrap();
    add(&s, "m3@a.example").unwrap();
    delete(&s, "m3@a.example", NOW).unwrap();
    assert_eq!(add(&s, "m4@a.example"), Err(MailboxRefusal::TooManyDeleted));
    restore(&s, "m1@a.example", NOW).unwrap();
    for bad in [0, Store::MAX_MAILBOXES_CEILING + 1] {
        assert!(s.set_max_mailboxes("a", bad, NOW).is_err());
    }
    assert_eq!(s.set_max_mailboxes("nobody", 3, NOW).unwrap(), None);
}

#[test]
fn how_much_they_hold() {
    let (_d, s) = two();
    let quota = |max| QuotaLimits {
        storage_bytes_max: max,
        ..DEFAULT_QUOTA
    };
    s.set_quota("a", &quota(40 * GIB)).unwrap();
    let with = |a: &str, q, storage| {
        let r = s.add_mailbox("a", by("t1"), a, Some(q), storage, NOW);
        r.unwrap()
    };
    let add = |a: &str, q| with(a, q, FREE);
    for q in [
        0,
        Store::MIN_MAILBOX_QUOTA - 1,
        Store::MAX_MAILBOX_QUOTA + 1,
        u64::MAX,
    ] {
        assert_eq!(add("jo@a.example", q), Err(MailboxRefusal::QuotaRange));
    }
    // What counts is the disk: half a GiB, and 1.25 times the quotas.
    let over = |mail_disk, elsewhere, max| {
        Err(MailboxRefusal::OverStorage {
            mail_disk,
            elsewhere: elsewhere * GIB,
            max: max * GIB,
        })
    };
    let disk = |quotas| GIB / 2 + quotas * GIB / 4 * 5;
    assert_eq!(add("jo@a.example", 32 * GIB), over(disk(32), 0, 40));
    // The project's other files count with it.
    let used = |mail_disk, elsewhere| StorageInUse {
        mail_disk,
        elsewhere: elsewhere * GIB,
    };
    let r = with("jo@a.example", 28 * GIB, used(0, 5));
    assert_eq!(r, over(disk(28), 5, 40));
    with("jo@a.example", 28 * GIB, used(0, 4)).unwrap();
    // The disk that is there is the same one, not another beside it.
    let r = with("al@a.example", 2 * GIB, used(disk(28), 3));
    assert_eq!(r, over(disk(30), 3, 40));
    with("al@a.example", 2 * GIB, used(disk(28), 2)).unwrap();
    assert_eq!(s.mail_disk_mib("a").unwrap(), disk(30) >> 20);
    // A deleted one still counts: it can come back.
    delete(&s, "al@a.example", NOW).unwrap();
    assert_eq!(s.mail_disk_mib("a").unwrap(), disk(30) >> 20);
    assert_eq!(add("bo@a.example", 2 * GIB), over(disk(32), 0, 40));
    // Over the limit after an operator lowered it: less is always allowed, more isn't, and what
    // fits on the disk that is there costs nothing.
    s.set_quota("a", &quota(20 * GIB)).unwrap();
    let to = |q, storage| {
        let c = MailboxChange {
            quota_bytes: Some(q),
            ..Default::default()
        };
        let r = s.change_mailbox("a", by("t1"), "jo@a.example", &c, storage, NOW);
        r.unwrap()
    };
    assert_eq!(to(24 * GIB, FREE).unwrap().quota_bytes, 24 * GIB);
    assert_eq!(to(26 * GIB, FREE), over(disk(28), 0, 20));
    to(26 * GIB, used(disk(28), 0)).unwrap();
    assert_eq!(to(27 * GIB, used(disk(28), 0)), over(disk(29), 0, 20));
    assert_eq!(to(1, FREE), Err(MailboxRefusal::QuotaRange));
}

#[test]
fn aliases() {
    let (_d, s) = two();
    second_domain(&s);
    add(&s, "jo@a.example").unwrap();
    add(&s, "al@a.example").unwrap();
    let jo = change(&s, "jo@a.example", plus("Sales@two.example")).unwrap();
    assert!(jo.aliases.contains(&"sales@two.example".to_string()));
    assert!(
        jo.aliases.contains(&"abuse@two.example".to_string()),
        "a domain gets its roles with its first address"
    );
    assert_eq!(
        change(&s, "jo@a.example", plus("sales@two.example")).unwrap(),
        jo
    );
    let taken = |a: &str| Err(MailboxRefusal::Taken(a.into()));
    let al = |c| change(&s, "al@a.example", c);
    assert_eq!(al(plus("sales@two.example")), taken("sales@two.example"));
    assert_eq!(al(plus("jo@a.example")), taken("jo@a.example"));
    assert_eq!(add(&s, "sales@two.example"), taken("sales@two.example"));
    assert_eq!(al(plus("al@a.example")), taken("al@a.example"));
    // A deleted mailbox keeps its own.
    delete(&s, "al@a.example", NOW).unwrap();
    let r = change(&s, "jo@a.example", plus("al@a.example"));
    assert_eq!(r, taken("al@a.example"));
    // The limit, the roles not counted; all or nothing.
    let more = |n: usize| MailboxChange {
        add_aliases: (0..n).map(|i| format!("x{i}@a.example")).collect(),
        ..Default::default()
    };
    let max = Store::MAX_MAILBOX_ALIASES;
    assert_eq!(
        change(&s, "jo@a.example", more(max)),
        Err(MailboxRefusal::TooManyAliases)
    );
    assert_eq!(list(&s)[1], jo);
    change(&s, "jo@a.example", more(max - 1)).unwrap();
    // One that isn't there is gone already.
    change(&s, "jo@a.example", minus("never@a.example")).unwrap();
}

#[test]
fn postmaster_and_abuse_always_reach_somebody() {
    let (_d, s) = two();
    add(&s, "jo@a.example").unwrap();
    add(&s, "al@a.example").unwrap();
    let role = "postmaster@a.example";
    let needed = |r: &str| Err(MailboxRefusal::RoleNeeded(r.into()));
    assert_eq!(change(&s, "jo@a.example", minus(role)), needed(role));
    // Moved, not doubled.
    change(&s, "al@a.example", plus(role)).unwrap();
    let holders = |r: &str| list(&s).iter().filter(|m| m.has(r)).count();
    assert_eq!((holders(role), holders("abuse@a.example")), (1, 1));
    // Deleting a holder hands them on.
    change(&s, "jo@a.example", plus(role)).unwrap();
    delete(&s, "jo@a.example", NOW).unwrap();
    assert_eq!((holders(role), holders("abuse@a.example")), (1, 1));
    assert!(list(&s)[0].has(role) && list(&s)[0].pending());
    let said = &s.mailbox_changes("a", 1).unwrap()[0].detail;
    assert!(
        said.ends_with("; al@a.example: +abuse@a.example, +postmaster@a.example"),
        "{said}"
    );
    // The last one on the domain may go; the next has the roles, and keeps them.
    delete(&s, "al@a.example", NOW).unwrap();
    assert!(add(&s, "bo@a.example").unwrap().has(role));
    assert!(!restore(&s, "al@a.example", NOW).unwrap().has(role));
    assert_eq!(holders(role), 1);
}

#[test]
fn deleted_for_thirty_days() {
    let (_d, s) = two();
    let jo = add(&s, "jo@a.example").unwrap();
    let suspended = MailboxChange {
        suspended: Some(true),
        ..Default::default()
    };
    change(&s, "jo@a.example", suspended).unwrap();
    let gone = delete(&s, "jo@a.example", NOW).unwrap();
    let due = NOW + 30 * DAY;
    assert_eq!(
        s.mailbox_plane("a").unwrap().unwrap().purge_unix(&gone),
        Some(due)
    );
    // Again, later: the date stays.
    assert_eq!(delete(&s, "jo@a.example", NOW + DAY).unwrap(), gone);
    assert_eq!(add(&s, "jo@a.example"), Err(MailboxRefusal::Deleted));
    let c = plus("x@a.example");
    assert_eq!(change(&s, "jo@a.example", c), Err(MailboxRefusal::Deleted));
    let back = restore(&s, "jo@a.example", due - 1).unwrap();
    assert_eq!(
        (back.id, back.state),
        (jo.id.clone(), MailboxState::Suspended)
    );
    restore(&s, "jo@a.example", due).expect("it is back already");
    assert_eq!(
        restore(&s, "no@a.example", NOW),
        Err(MailboxRefusal::NotFound)
    );

    let id = mbx(&s, "a");
    let purge = |m: &str, now| s.purge_mailbox(&id, m, now).unwrap();
    assert_eq!(
        purge(&jo.id, due + DAY),
        MailboxPurge::NotDue,
        "not deleted"
    );
    // In the same second as the last, so it counts as a second later.
    delete(&s, "jo@a.example", NOW).unwrap();
    let due = due + 1;
    assert_eq!(purge(&jo.id, due - 1), MailboxPurge::NotDue);
    assert!(!s.mailbox_purged(&id, &jo.id).unwrap());
    assert_eq!(
        restore(&s, "jo@a.example", due),
        Err(MailboxRefusal::PurgeDue)
    );
    assert_eq!(
        s.purge_mailbox(&mbx(&s, "b"), &jo.id, due).unwrap(),
        MailboxPurge::NotFound
    );
    assert_eq!(purge(&jo.id, due), MailboxPurge::Done);
    assert_eq!(purge(&jo.id, due), MailboxPurge::NotFound);
    assert!(s.mailbox_purged(&id, &jo.id).unwrap());
    assert!(!s.mailbox_purged(&id, "another").unwrap());
    // The address is free, for a mailbox that isn't the old one.
    assert_ne!(add(&s, "jo@a.example").unwrap().id, jo.id);
}

/// Without approval there is nothing new, but a mailbox can still be deleted.
#[test]
fn a_revoked_project_can_only_delete() {
    let (_d, s) = two();
    add(&s, "jo@a.example").unwrap();
    add(&s, "al@a.example").unwrap();
    s.revoke_mail("a", "", NOW).unwrap();
    let no = Err(MailboxRefusal::NotApproved);
    assert_eq!(add(&s, "bo@a.example"), no);
    assert_eq!(change(&s, "jo@a.example", plus("x@a.example")), no);
    delete(&s, "jo@a.example", NOW).unwrap();
    assert_eq!(restore(&s, "jo@a.example", NOW), no);
}

/// A project deleted, or its name taken again: nothing of the old one's is inherited.
#[test]
fn a_new_project_of_the_name_inherits_nothing() {
    let (_d, s) = two();
    let jo = add(&s, "jo@a.example").unwrap();
    let old = mbx(&s, "a");
    // As if the teardown had missed the plane.
    let p = s.get_project("a").unwrap().unwrap();
    s.delete_project("a").unwrap();
    let p = Project {
        generation: None,
        ..p
    };
    s.create_project(&p).unwrap();
    assert_eq!(s.mailbox_plane("a").unwrap(), None);
    assert_eq!(s.list_mailboxes("a").unwrap(), None);
    assert!(s.mailbox_changes("a", 9).unwrap().is_empty());
    assert_eq!(s.list_mailbox_planes().unwrap().len(), 1, "b's");
    s.approve_mail("a", "", NOW).unwrap();
    let PlaneEnable::Enabled(new) = s.enable_mailboxes("a", "t1", ROOM, NOW).unwrap() else {
        panic!("not enabled");
    };
    assert_ne!(new.mbx_id, old);
    assert_eq!(list(&s), []);
    assert!(s.mailbox_purged(&old, &jo.id).unwrap());
    // The ordinary teardown.
    assert!(s.delete_mailbox_plane("a", NOW).unwrap());
    assert!(!s.delete_mailbox_plane("a", NOW).unwrap());
    assert!(s.mailbox_purged(&new.mbx_id, "any").unwrap());
    assert!(
        !s.mailbox_purged("a", "any").unwrap(),
        "never by a project's name"
    );
    assert!(s.mailbox_plane("b").unwrap().is_some());
    // Records go once no copy of the mail can be left.
    let later = NOW + Store::PURGED_KEPT_SECS + 1;
    s.delete_mailbox_plane("b", later).unwrap();
    assert!(!s.mailbox_purged(&new.mbx_id, "any").unwrap());
}

#[test]
fn what_the_vm_has() {
    let (_d, s) = two();
    let jo = add(&s, "jo@a.example").unwrap();
    let id = mbx(&s, "a");
    let applied = |mbx: &str, rev| s.mailbox_applied(mbx, &jo.id, rev, "7").unwrap();
    assert!(!applied(&id, jo.revision + 1), "no such revision");
    assert!(
        !applied(&mbx(&s, "b"), jo.revision),
        "another customer's VM"
    );
    for bad in ["", "7 7", "\n", &"7".repeat(65)] {
        assert!(s.mailbox_applied(&id, &jo.id, jo.revision, bad).is_err());
    }
    assert!(applied(&id, jo.revision));
    let m = &list(&s)[0];
    assert!(!m.pending() && m.vm_account_id.as_deref() == Some("7"));
    let two = change(&s, "jo@a.example", plus("x@a.example")).unwrap();
    assert!(two.pending());
    assert!(applied(&id, two.revision));
    // A late answer to the first takes nothing back.
    assert!(applied(&id, jo.revision));
    assert!(!list(&s)[0].pending());
}

#[test]
fn the_log_says_who_and_what_and_ends_somewhere() {
    let (_d, s) = two();
    add(&s, "jo@a.example").unwrap();
    change(&s, "jo@a.example", plus("x@a.example")).unwrap();
    change(&s, "jo@a.example", plus("x@a.example")).unwrap();
    let log = s.mailbox_changes("a", 9).unwrap();
    let said = |e: &MailboxChangeEntry| format!("{} {} {} {}", e.who, e.what, e.address, e.detail);
    let said: Vec<_> = log.iter().map(said).collect();
    assert_eq!(
        said,
        [
            "t1 change jo@a.example +x@a.example",
            "t1 add jo@a.example quota 2048 MiB, +postmaster@a.example, +abuse@a.example",
            "operator enable  ",
        ]
    );
    let txn = s.db.begin_write().unwrap();
    let id = mbx(&s, "a");
    for _ in 0..Store::MAILBOX_LOG_KEPT + 5 {
        let e = super::super::mailbox_plane::entry(NOW, "x", "y");
        Store::log_mailbox_change_in(&txn, &id, e).unwrap();
    }
    txn.commit().unwrap();
    let kept = s.mailbox_changes("a", usize::MAX).unwrap();
    assert_eq!(kept.len() as u64, Store::MAILBOX_LOG_KEPT);
    assert_eq!(s.mailbox_changes("b", 9).unwrap().len(), 1, "each its own");
}

/// A row this build can't read stops a change: the rules can't be kept without it.
#[test]
fn an_unreadable_mailbox_stops_changes() {
    let (_d, s) = two();
    add(&s, "jo@a.example").unwrap();
    spoil(&s, "zz@a.example", b"{");
    assert!(
        s.add_mailbox("a", by("t1"), "al@a.example", None, FREE, NOW)
            .is_err()
    );
    assert!(s.list_mailboxes("a").is_err());
    s.add_mailbox("b", by("t2"), "al@b.example", None, FREE, NOW)
        .unwrap()
        .unwrap();
}

/// What a newer build wrote is never written back as "unknown".
#[test]
fn a_newer_builds_rows_stay_as_they_are() {
    let (_d, s) = two();
    let jo = add(&s, "jo@a.example").unwrap();
    add(&s, "al@a.example").unwrap();
    let raw = || {
        let key = format!("{}|jo@a.example", mbx(&s, "a"));
        let t = s.db.begin_read().unwrap().open_table(MAILBOXES).unwrap();
        t.get(key.as_str()).unwrap().unwrap().value().to_vec()
    };
    let newer = Err(MailboxRefusal::Unknown);
    let mut state = serde_json::to_value(&jo).unwrap();
    state["state"] = "migrating".into();
    let mut password = serde_json::to_value(&jo).unwrap();
    password["passwords"] = serde_json::json!([{"tag": "t", "name": "n", "state": "expiring"}]);
    for row in [state, password] {
        let row = row.to_string().into_bytes();
        spoil(&s, "jo@a.example", &row);
        assert_eq!(
            change(&s, "al@a.example", plus("postmaster@a.example")),
            newer
        );
        assert_eq!(change(&s, "jo@a.example", plus("x@a.example")), newer);
        assert_eq!(delete(&s, "jo@a.example", NOW), newer);
        assert!(s.mailbox_applied(&mbx(&s, "a"), &jo.id, 1, "7").is_err());
        assert_eq!(raw(), row);
        change(&s, "al@a.example", plus("y@a.example")).expect("another one");
        change(&s, "al@a.example", minus("y@a.example")).unwrap();
    }
    let plane = |p: &[u8]| {
        let txn = s.db.begin_write().unwrap();
        txn.open_table(MAILBOX_PLANE)
            .unwrap()
            .insert("a", p)
            .unwrap();
        txn.commit().unwrap();
    };
    let id = mbx(&s, "a");
    let mut p = serde_json::to_value(s.mailbox_plane("a").unwrap()).unwrap();
    p["state"] = "moving".into();
    plane(p.to_string().as_bytes());
    assert!(s.set_max_mailboxes("a", 3, NOW).is_err());
    let max = s.mailbox_plane("a").unwrap().unwrap().max_mailboxes;
    assert_eq!(max, Store::DEFAULT_MAX_MAILBOXES);
    // A teardown needs only the name.
    plane(format!(r#"{{"mbx_id":"{id}"}}"#).as_bytes());
    assert!(s.mailbox_plane("a").is_err());
    assert!(s.delete_mailbox_plane("a", NOW).unwrap());
}

/// Roles count too: they can come from any number of domains.
#[test]
fn roles_without_end() {
    let domains = || (0..40).map(|i| format!("d{i}.example"));
    let (_d, s) = two();
    let plane = s.mailbox_plane("a").unwrap().unwrap();
    let mut b = super::super::mailbox_rules::Book {
        by: by("t1"),
        plane: &plane,
        storage_max: u64::MAX,
        storage: FREE,
        ready: domains().collect(),
        rows: vec![],
    };
    b.add("jo@d0.example", None, NOW).unwrap();
    let roles = |r: &str| MailboxChange {
        add_aliases: domains().map(|d| format!("{r}@{d}")).collect(),
        ..Default::default()
    };
    b.change("jo@d0.example", &roles("abuse")).unwrap();
    let r = b.change("jo@d0.example", &roles("postmaster"));
    assert_eq!(r, Err(MailboxRefusal::TooManyAliases));
}

/// Each domain's roles go to somebody there, and first to who can read them.
#[test]
fn roles_of_two_domains_are_handed_on() {
    let (_d, s) = two();
    second_domain(&s);
    for a in [
        "jo@a.example",
        "al@a.example",
        "bo@a.example",
        "cy@two.example",
    ] {
        add(&s, a).unwrap();
    }
    change(&s, "jo@a.example", plus("abuse@two.example")).unwrap();
    let suspended = MailboxChange {
        suspended: Some(true),
        ..Default::default()
    };
    change(&s, "al@a.example", suspended).unwrap();
    delete(&s, "jo@a.example", NOW).unwrap();
    let has = |a: &str, r: &str| list(&s).iter().any(|m| m.address == a && m.has(r));
    assert!(has("bo@a.example", "postmaster@a.example"));
    assert!(has("cy@two.example", "abuse@two.example"));
    // On a domain that is lost the holder keeps them, and says so.
    s.remove_domain("a.example").unwrap();
    let role = "abuse@a.example";
    let r = change(&s, "bo@a.example", minus(role));
    assert_eq!(r, Err(MailboxRefusal::RoleNeeded(role.into())));
}

/// More than a mailbox can have is refused before anything is read, whoever asks.
#[test]
fn a_huge_change_is_refused_unread() {
    let (_d, s) = two();
    let many = |n: usize| {
        (0..n)
            .map(|i| format!("x{i}@a.example"))
            .collect::<Vec<_>>()
    };
    let max = Store::MAX_MAILBOX_ADDRESSES;
    let ask = |add, remove| {
        let c = MailboxChange {
            add_aliases: add,
            remove_aliases: remove,
            ..Default::default()
        };
        s.change_mailbox("nobody", by("t1"), "jo@a.example", &c, FREE, NOW)
            .unwrap()
    };
    let no = Err(MailboxRefusal::TooManyAliases);
    assert_eq!(ask(many(max + 1), vec![]), no);
    assert_eq!(ask(vec![], many(max + 1)), no);
    assert_eq!(ask(many(max), many(max)), Err(MailboxRefusal::ProjectGone));
}

/// Write `row` as project a's mailbox `address`.
pub(super) fn spoil(s: &Store, address: &str, row: &[u8]) {
    let key = format!("{}|{address}", mbx(s, "a"));
    let txn = s.db.begin_write().unwrap();
    txn.open_table(MAILBOXES)
        .unwrap()
        .insert(key.as_str(), row)
        .unwrap();
    txn.commit().unwrap();
}
