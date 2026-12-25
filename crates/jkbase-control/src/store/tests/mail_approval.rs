//! MB2 mail approval: nothing without it, revoke stops everything and deletes nothing, approving
//! again restores it, it's bound to the owner, writes serialize, and the one-time migration.

use super::mail_inbound::{all, receiver, report};
use super::mail_send::NOW;
use super::*;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, InboundReserveResponse, RcptDefer, RcptReject, RcptResponse,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn rcpt(store: &Store, addr: &str) -> RcptResponse {
    store.mail_inbound_rcpt(addr, NOW, &all).unwrap()
}

fn reserve(store: &Store, in_id: &str, rcpt: &str) -> InboundReserveResponse {
    let to = [AcceptedRecipient {
        project_id: "p1".into(),
        recipient: rcpt.into(),
        mailbox: None,
    }];
    store
        .reserve_mail_inbound(in_id, &to, NOW, &all)
        .unwrap()
        .unwrap()
}

fn in_id(n: u32) -> String {
    format!("in_{n:032x}")
}

fn state(store: &Store, p: &str) -> Option<MailApprovalState> {
    store.get_mail_approval(p).unwrap().map(|a| a.state)
}

#[test]
fn without_approval_nothing_is_allowed() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    assert!(
        store
            .claim_domain(&domain("a.example.com", "a", "t1", DomainStatus::Active))
            .unwrap()
    );
    assert!(!store.mail_approved("a").unwrap());
    assert!(store.get_mail_approval("a").unwrap().is_none());
    assert!(store.list_mail_approvals().unwrap().is_empty());
    assert!(matches!(
        store
            .add_mail_domain("a.example.com", "a", "t1", NOW)
            .unwrap(),
        MailDomainAdd::NotApproved
    ));
    assert_eq!(
        store.revoke_mail("a", "", NOW).unwrap(),
        ApprovalWrite::NotApproved
    );
    assert_eq!(
        store.approve_mail("nope", "", NOW).unwrap(),
        ApprovalWrite::ProjectGone
    );
    assert_eq!(
        store.revoke_mail("nope", "", NOW).unwrap(),
        ApprovalWrite::ProjectGone
    );
    // An outbound request is just a note; approving it needs mail approval first.
    store
        .request_mail_outbound("a", "t1", "receipts", NOW)
        .unwrap();
    assert_eq!(
        store.approve_mail_outbound("a", NOW).unwrap(),
        OutboundWrite::MailNotApproved
    );
    assert!(!store.mail_outbound_approved("a").unwrap());
    // Requested isn't approved either.
    assert_eq!(
        store
            .request_mail_approval("a", "t1", "inbound support mail", NOW)
            .unwrap(),
        ApprovalWrite::Done
    );
    assert_eq!(state(&store, "a"), Some(MailApprovalState::Requested));
    assert!(matches!(
        store
            .add_mail_domain("a.example.com", "a", "t1", NOW)
            .unwrap(),
        MailDomainAdd::NotApproved
    ));
    // Another tenant can't ask on its behalf.
    assert_eq!(
        store.request_mail_approval("a", "t2", "", NOW).unwrap(),
        ApprovalWrite::ProjectGone
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn requests_never_move_the_state_and_writes_are_idempotent() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    store.request_mail_approval("a", "t1", "first", 1).unwrap();
    assert_eq!(
        store.approve_mail("a", "ok", 2).unwrap(),
        ApprovalWrite::Done
    );
    assert_eq!(
        store.approve_mail("a", "again", 3).unwrap(),
        ApprovalWrite::Unchanged
    );
    store.request_mail_approval("a", "t1", "second", 4).unwrap();
    let a = store.get_mail_approval("a").unwrap().unwrap();
    assert_eq!(a.state, MailApprovalState::Approved);
    assert_eq!(
        (a.request_note.as_str(), a.requested_unix),
        ("second", Some(1))
    );
    assert_eq!((a.admin_note.as_str(), a.approved_unix), ("ok", Some(2)));

    assert_eq!(
        store.revoke_mail("a", "abuse", 5).unwrap(),
        ApprovalWrite::Done
    );
    assert_eq!(
        store.revoke_mail("a", "abuse", 6).unwrap(),
        ApprovalWrite::Unchanged
    );
    // A revoked tenant's request can't hide the revoke (or re-open itself).
    store.request_mail_approval("a", "t1", "please", 7).unwrap();
    assert_eq!(state(&store, "a"), Some(MailApprovalState::Revoked));
    assert!(!store.mail_approved("a").unwrap());
    // Re-approve.
    assert_eq!(store.approve_mail("a", "", 8).unwrap(), ApprovalWrite::Done);
    let a = store.get_mail_approval("a").unwrap().unwrap();
    assert_eq!(
        (a.state, a.approved_unix, a.revoked_unix),
        (MailApprovalState::Approved, Some(8), Some(5))
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn revoke_stops_all_mail_deletes_nothing_and_reapproval_restores_it() {
    let (store, path) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    store.request_mail_outbound("p1", "t1", "", NOW).unwrap();
    store.approve_mail_outbound("p1", NOW).unwrap();
    let md = store.get_mail_domain("acme.test").unwrap().unwrap();
    assert_eq!(
        store.list_publishable_mail_domains().unwrap().domains.len(),
        1
    );
    assert!(matches!(
        rcpt(&store, "x@acme.test"),
        RcptResponse::Accept { .. }
    ));
    let outbound = store.get_mail_outbound("p1").unwrap().unwrap();

    assert_eq!(
        store.revoke_mail("p1", "", NOW).unwrap(),
        ApprovalWrite::Done
    );
    // Stopped: DNS (and so the provider) drops it, inbound answers like a domain we don't host.
    assert!(
        store
            .list_publishable_mail_domains()
            .unwrap()
            .domains
            .is_empty()
    );
    assert!(store.list_approved_mail_outbound().unwrap().is_empty());
    assert!(matches!(
        rcpt(&store, "x@acme.test"),
        RcptResponse::Reject {
            reason: RcptReject::UnknownDomain
        }
    ));
    assert_eq!(
        reserve(&store, &in_id(1), "x@acme.test"),
        InboundReserveResponse::Defer {
            reason: RcptDefer::Unavailable
        }
    );
    assert!(
        !store
            .record_mail_inbound_accepted(&report(&in_id(2), "p1", &["x@acme.test"]), NOW, &all)
            .unwrap()
    );
    // A new domain can't be added, and verify's keys aren't minted for it.
    assert!(
        store
            .claim_domain(&domain("b.test", "p1", "t1", DomainStatus::Active))
            .unwrap()
    );
    assert!(matches!(
        store.add_mail_domain("b.test", "p1", "t1", NOW).unwrap(),
        MailDomainAdd::NotApproved
    ));
    // Nothing deleted: the domain, its key, the outbound row, even past every sweep.
    assert!(
        store
            .gc_mail_domains(NOW + 365 * 86_400)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.get_mail_domain("acme.test").unwrap().unwrap().dom_id,
        md.dom_id
    );
    assert!(store.get_dkim_state(&md.dom_id).unwrap().is_some());
    let kept = store.get_mail_outbound("p1").unwrap().unwrap();
    assert_eq!(
        (kept.state, kept.mail_id.as_str()),
        (OutboundState::Approved, outbound.mail_id.as_str())
    );

    // Approved again: everything is back, under the same names (no tenant DNS change).
    assert_eq!(
        store.approve_mail("p1", "", NOW).unwrap(),
        ApprovalWrite::Done
    );
    let p = store.list_publishable_mail_domains().unwrap().domains;
    assert_eq!(p[0].domain.dom_id, md.dom_id);
    assert_eq!(
        store.list_approved_mail_outbound().unwrap()[0].mail_id,
        outbound.mail_id
    );
    assert!(matches!(
        rcpt(&store, "x@acme.test"),
        RcptResponse::Accept { .. }
    ));
    assert_eq!(
        reserve(&store, &in_id(3), "x@acme.test"),
        InboundReserveResponse::Reserved
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn mail_reserved_before_a_revoke_is_still_recorded() {
    // It got its `250` while approved: dropping it at the report would lose accepted mail, so it
    // is recorded and delivery holds it (mail/inbound.rs) until approval is back.
    let (store, path) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    assert_eq!(
        reserve(&store, &in_id(1), "x@acme.test"),
        InboundReserveResponse::Reserved
    );
    store.revoke_mail("p1", "", NOW).unwrap();
    assert!(
        store
            .record_mail_inbound_accepted(&report(&in_id(1), "p1", &["x@acme.test"]), NOW, &all)
            .unwrap()
    );
    assert!(
        store
            .get_mail_inbound(&in_id(1), "p1", "x@acme.test")
            .unwrap()
            .is_some()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn approval_is_bound_to_the_projects_owner() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    store.approve_mail("a", "", NOW).unwrap();
    assert!(store.mail_approved("a").unwrap());
    // Deleted (without the teardown step) and re-registered by someone else: not approved.
    store.delete_project("a").unwrap();
    assert!(!store.mail_approved("a").unwrap());
    project(&store, "a", "t2");
    assert!(!store.mail_approved("a").unwrap());
    assert!(store.list_mail_approvals().unwrap().is_empty());
    assert_eq!(
        store.revoke_mail("a", "", NOW).unwrap(),
        ApprovalWrite::NotApproved
    );
    // The new owner's request replaces the stale row.
    store.request_mail_approval("a", "t2", "", NOW).unwrap();
    let a = store.get_mail_approval("a").unwrap().unwrap();
    assert_eq!(
        (a.tenant_id.as_str(), a.state),
        ("t2", MailApprovalState::Requested)
    );
    store.approve_mail("a", "", NOW).unwrap();
    assert_eq!(
        store.get_mail_approval("a").unwrap().unwrap().tenant_id,
        "t2"
    );
    assert!(store.delete_mail_approval("a").unwrap());
    assert!(!store.mail_approved("a").unwrap());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn concurrent_writes_serialize() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    let race = |f: fn(&Store) -> ApprovalWrite| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let s = store.clone();
                std::thread::spawn(move || f(&s))
            })
            .collect();
        let out: Vec<ApprovalWrite> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        out.iter().filter(|w| **w == ApprovalWrite::Done).count()
    };
    assert_eq!(race(|s| s.approve_mail("a", "", NOW).unwrap()), 1);
    assert_eq!(race(|s| s.revoke_mail("a", "", NOW).unwrap()), 1);
    assert_eq!(race(|s| s.approve_mail("a", "", NOW).unwrap()), 1);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn no_reserve_after_a_revoke_commits_takes_mail() {
    let (store, path) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    let revoked = Arc::new(AtomicBool::new(false));
    let started = Arc::new(std::sync::Barrier::new(2));
    let worker = {
        let (s, revoked, started) = (store.clone(), revoked.clone(), started.clone());
        std::thread::spawn(move || {
            // One reserve before the revoke can start, then keep going until 20 began after it
            // committed: the test can't pass by finishing before the revoke.
            let first = reserve(&s, &in_id(0), "u0@acme.test");
            started.wait();
            let mut late = Vec::new();
            let mut n = 1;
            while late.len() < 20 {
                let after = revoked.load(Ordering::SeqCst);
                let r = reserve(&s, &in_id(n), &format!("u{n}@acme.test"));
                if after {
                    late.push(r);
                }
                n += 1;
            }
            (first, late)
        })
    };
    started.wait();
    store.revoke_mail("p1", "", NOW).unwrap();
    revoked.store(true, Ordering::SeqCst);
    let (first, late) = worker.join().unwrap();
    assert_eq!(first, InboundReserveResponse::Reserved);
    assert!(
        late.iter().all(|r| *r
            == InboundReserveResponse::Defer {
                reason: RcptDefer::Unavailable
            }),
        "{late:?}"
    );
    let _ = std::fs::remove_file(&path);
}

/// What the store looked like before mail approval existed: drop `projects`' rows and the marker.
fn unmigrate(store: &Store, projects: &[&str]) {
    let txn = store.db.begin_write().unwrap();
    {
        let mut t = txn.open_table(MAIL_APPROVALS).unwrap();
        for p in projects {
            t.remove(*p).unwrap();
        }
        txn.open_table(MAIL_GLOBAL)
            .unwrap()
            .remove("approval_backfill_v1")
            .unwrap();
    }
    txn.commit().unwrap();
}

#[test]
fn the_migration_grants_approved_outbound_once() {
    let (store, path) = tmp_db();
    // a: approved for outbound. b: only requested. c: approved, then its slug changed hands.
    for (p, t) in [("a", "t1"), ("b", "t1"), ("c", "t1")] {
        project(&store, p, t);
        store.approve_mail(p, "", 1).unwrap();
        store.request_mail_outbound(p, t, "receipts", 1).unwrap();
    }
    // d: approved for outbound, then its mail revoked; the revoke is what the migration must keep.
    project(&store, "d", "t1");
    store.approve_mail("d", "", 1).unwrap();
    store.request_mail_outbound("d", "t1", "", 1).unwrap();
    for p in ["a", "c", "d"] {
        store.approve_mail_outbound(p, 2).unwrap();
    }
    store.revoke_mail("d", "abuse", 2).unwrap();
    store.delete_project("c").unwrap();
    project(&store, "c", "t2");
    let d_row = store.get_mail_approval("d").unwrap();
    unmigrate(&store, &["a", "b", "c"]);
    assert!(!store.mail_outbound_approved("a").unwrap());
    drop(store);

    let store = Store::open(&path).unwrap();
    let a = store.get_mail_approval("a").unwrap().unwrap();
    assert_eq!(
        (a.state, a.tenant_id.as_str()),
        (MailApprovalState::Approved, "t1")
    );
    assert_eq!(a.request_note, "receipts");
    assert!(a.admin_note.starts_with("migrated"));
    assert!(store.mail_outbound_approved("a").unwrap());
    assert!(
        store.get_mail_approval("b").unwrap().is_none(),
        "a request implies nothing"
    );
    assert!(
        store.get_mail_approval("c").unwrap().is_none(),
        "a former owner's approval"
    );
    assert_eq!(
        store.get_mail_approval("d").unwrap(),
        d_row,
        "an admin's revoke stands"
    );
    assert!(!store.mail_outbound_approved("d").unwrap());

    // Once only: a revoke after it survives every later start.
    store.revoke_mail("a", "", 3).unwrap();
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(state(&store, "a"), Some(MailApprovalState::Revoked));
    assert!(!store.mail_outbound_approved("a").unwrap());
    let _ = std::fs::remove_file(&path);
}
