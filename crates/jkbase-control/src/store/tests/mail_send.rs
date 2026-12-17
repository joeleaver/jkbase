//! M2 outbound: approval, the policy gate (§4(d)), the ledger, events, suppression and the
//! reputation gate (§4(f)) — the §5 invariants that live in the store.

use super::*;
use crate::mail::dkim::{DkimKey, Selector};
use jkbase_common::mail_edge::{
    Authorization, AuthorizeRequest, AuthorizeResponse, CheckResponse, ProviderEvent,
    ProviderEventKind, RefusalCode, Stream,
};

pub(super) const NOW: u64 = 1_800_000_000;
pub(super) const SUFFIX: &str = "m.jkbase.test";

pub(super) fn dkim() -> DkimKey {
    DkimKey {
        selector: Selector::Jk1,
        private_pkcs8_b64: "priv".into(),
        public_spki_b64: "pub".into(),
        created_unix: 1,
    }
}

/// Project `p` of tenant `t`, sending from `host`: verified mail domain, a key, outbound approved
/// and provisioned. Returns the key secret.
pub(super) fn sender(store: &Store, p: &str, t: &str, host: &str) -> String {
    if store.get_project(p).unwrap().is_none() {
        project(store, p, t);
    }
    assert!(
        store
            .claim_domain(&domain(host, p, t, DomainStatus::Active))
            .unwrap()
    );
    let md = match store.add_mail_domain(host, p, t, NOW).unwrap() {
        MailDomainAdd::Added(md) => md,
        _ => panic!("add"),
    };
    assert_eq!(
        store.verify_mail_domain(&md, dkim(), NOW).unwrap(),
        MailDomainWrite::Done
    );
    assert_eq!(
        store.request_mail_outbound(p, t, "receipts", NOW).unwrap(),
        OutboundWrite::Done
    );
    let _ = store.approve_mail_outbound(p, NOW).unwrap();
    provision(store, p, host, &md.dom_id);
    match store.create_mail_key(p, t, "k").unwrap() {
        MailKeyCreate::Created(_, secret) => secret,
        _ => panic!("key"),
    }
}

pub(super) fn provision(store: &Store, p: &str, host: &str, dom_id: &str) {
    let o = store.get_mail_outbound(p).unwrap().unwrap();
    let mut prov = store
        .get_mail_provisioned(&o.mail_id)
        .unwrap()
        .unwrap_or_default();
    prov.mail_id = o.mail_id.clone();
    prov.project_id = p.into();
    prov.streams = vec![Stream::Transactional];
    prov.identities.insert(
        host.into(),
        ProvisionedIdentity {
            dom_id: dom_id.into(),
            selector: Selector::Jk1,
            public_spki_b64: "pub".into(),
        },
    );
    store.put_mail_provisioned(&prov).unwrap();
}

/// The pages' host the harness's unsubscribe links name.
pub(super) const WEB_HOST: &str = "mail.jkbase.test";

pub(super) fn req(secret: &str, from: &str, to: &[&str]) -> AuthorizeRequest {
    AuthorizeRequest {
        key_secret: Some(secret.into()),
        gateway_ticket: None,
        stream: Stream::Transactional,
        from: from.into(),
        sender: None,
        recipients: to.iter().map(|s| s.to_string()).collect(),
        size: 1000,
        list: None,
        body_hash: None,
    }
}

pub(super) fn authorize_at(store: &Store, r: &AuthorizeRequest, now: u64) -> AuthorizeResponse {
    store
        .authorize_mail_send(
            r,
            AuthorizeCtx {
                now,
                mail_suffix: SUFFIX,
                web_host: WEB_HOST,
                mailto: true,
                host_id: "",
                gateway: None,
                burst: &mut |_| true,
            },
        )
        .unwrap()
}

pub(super) fn authorize(store: &Store, r: &AuthorizeRequest) -> AuthorizeResponse {
    authorize_at(store, r, NOW)
}

pub(super) fn ok(r: AuthorizeResponse) -> Authorization {
    match r {
        AuthorizeResponse::Authorized(a) => a,
        AuthorizeResponse::Refused(f) => panic!("refused: {f:?}"),
    }
}

pub(super) fn code(r: AuthorizeResponse) -> RefusalCode {
    match r {
        AuthorizeResponse::Refused(f) => f.code,
        AuthorizeResponse::Authorized(a) => panic!("authorized: {a:?}"),
    }
}

pub(super) fn event(n: &str, provider_id: &str, kind: ProviderEventKind) -> ProviderEvent {
    ProviderEvent {
        notification_id: n.into(),
        provider_message_id: provider_id.into(),
        kind,
        timestamp: NOW,
    }
}

#[test]
fn outbound_is_off_until_approved_and_provisioned() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    assert!(
        store
            .claim_domain(&domain("a.example.com", "a", "t1", DomainStatus::Active))
            .unwrap()
    );
    let md = match store
        .add_mail_domain("a.example.com", "a", "t1", NOW)
        .unwrap()
    {
        MailDomainAdd::Added(md) => md,
        _ => panic!(),
    };
    store.verify_mail_domain(&md, dkim(), NOW).unwrap();
    let secret = match store.create_mail_key("a", "t1", "k").unwrap() {
        MailKeyCreate::Created(_, s) => s,
        _ => panic!(),
    };
    let r = req(&secret, "hi@a.example.com", &["x@dest.example"]);
    assert_eq!(code(authorize(&store, &r)), RefusalCode::NotApproved);
    // A request alone doesn't open it; an approve without a request is refused.
    assert_eq!(
        store.approve_mail_outbound("a", NOW).unwrap(),
        OutboundWrite::ProjectGone
    );
    store
        .request_mail_outbound("a", "t1", "receipts", NOW)
        .unwrap();
    assert_eq!(code(authorize(&store, &r)), RefusalCode::NotApproved);
    assert!(!store.mail_outbound_approved("a").unwrap());
    assert_eq!(
        store.approve_mail_outbound("a", NOW).unwrap(),
        OutboundWrite::Done
    );
    assert_eq!(
        store.approve_mail_outbound("a", NOW).unwrap(),
        OutboundWrite::Unchanged
    );
    // Approved but nothing at the provider yet.
    assert_eq!(code(authorize(&store, &r)), RefusalCode::NotApproved);
    provision(&store, "a", "a.example.com", &md.dom_id);
    let a = ok(authorize(&store, &r));
    let o = store.get_mail_outbound("a").unwrap().unwrap();
    assert_eq!(o.mail_id.len(), 16);
    assert_eq!(a.provider_tenant, format!("prj-{}-tx", o.mail_id));
    assert_eq!(a.configuration_set, a.provider_tenant);
    // An identity provisioned for an older dom_id (the domain was removed and re-added) doesn't count.
    provision(&store, "a", "a.example.com", "dom-stale");
    assert_eq!(code(authorize(&store, &r)), RefusalCode::FromNotAllowed);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn keys_are_rebound_to_the_current_owner() {
    let (store, path) = tmp_db();
    let secret = sender(&store, "a", "t1", "a.example.com");
    assert_eq!(
        code(authorize(
            &store,
            &req("jkmk_nope", "hi@a.example.com", &["x@d.example"])
        )),
        RefusalCode::Unauthorized
    );
    ok(authorize(
        &store,
        &req(&secret, "hi@a.example.com", &["x@d.example"]),
    ));
    // The project is deleted and the slug re-registered by another tenant: the old key is dead, and
    // the new owner starts unapproved with a fresh mail_id.
    let old = store.get_mail_outbound("a").unwrap().unwrap();
    store.delete_mail_outbound("a").unwrap();
    store.delete_project("a").unwrap();
    project(&store, "a", "t2");
    assert_eq!(
        code(authorize(
            &store,
            &req(&secret, "hi@a.example.com", &["x@d.example"])
        )),
        RefusalCode::Unauthorized
    );
    assert!(store.get_mail_outbound("a").unwrap().is_none());
    store.request_mail_outbound("a", "t2", "", NOW).unwrap();
    assert_ne!(
        store.get_mail_outbound("a").unwrap().unwrap().mail_id,
        old.mail_id
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_stale_outbound_row_of_a_former_owner_counts_for_nothing() {
    let (store, path) = tmp_db();
    sender(&store, "a", "t1", "a.example.com");
    // Project deleted without the outbound teardown (a failed step), then re-registered.
    store.delete_project("a").unwrap();
    project(&store, "a", "t2");
    assert!(store.get_mail_outbound("a").unwrap().is_none());
    assert!(!store.mail_outbound_approved("a").unwrap());
    assert!(store.list_approved_mail_outbound().unwrap().is_empty());
    assert_eq!(
        store.approve_mail_outbound("a", NOW).unwrap(),
        OutboundWrite::ProjectGone
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn from_must_be_on_the_projects_own_verified_domain() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let _b = sender(&store, "b", "t2", "b.example.com");
    let refused = |from: &str, sender_hdr: Option<&str>| {
        let mut r = req(&a, from, &["x@d.example"]);
        r.sender = sender_hdr.map(str::to_string);
        code(authorize(&store, &r))
    };
    // P0-MAIL-2: another project's verified domain, a look-alike, the platform's own mail zone.
    assert_eq!(
        refused("ceo@b.example.com", None),
        RefusalCode::FromNotAllowed
    );
    assert_eq!(
        refused("x@evila.example.com", None),
        RefusalCode::FromNotAllowed
    );
    assert_eq!(refused("x@example.com", None), RefusalCode::FromNotAllowed);
    assert_eq!(
        refused("unsub@m.jkbase.test", None),
        RefusalCode::FromNotAllowed
    );
    assert_eq!(refused("not-an-address", None), RefusalCode::FromNotAllowed);
    // Sender is held to the same rule.
    assert_eq!(
        refused("hi@a.example.com", Some("x@b.example.com")),
        RefusalCode::FromNotAllowed
    );
    // A subdomain of a verified domain is fine, and so is a matching Sender.
    let mut r = req(&a, "hi@news.a.example.com", &["x@d.example"]);
    r.sender = Some("ops@A.Example.com".into());
    ok(authorize(&store, &r));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn recipients_size_and_stream_are_checked() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    assert_eq!(
        code(authorize(&store, &req(&a, "hi@a.example.com", &[]))),
        RefusalCode::BadRecipients
    );
    let many: Vec<String> = (0..51).map(|i| format!("u{i}@d.example")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    assert_eq!(
        code(authorize(&store, &req(&a, "hi@a.example.com", &many))),
        RefusalCode::BadRecipients
    );
    assert_eq!(
        code(authorize(&store, &req(&a, "hi@a.example.com", &["nope"]))),
        RefusalCode::BadRecipients
    );
    // Case-folded duplicates are one recipient.
    let sent = ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["U@D.example", "u@d.example"]),
    ));
    assert_eq!(
        store
            .get_mail_send(&sent.send_id)
            .unwrap()
            .unwrap()
            .recipients,
        vec!["u@d.example".to_string()]
    );
    let mut big = req(&a, "hi@a.example.com", &["x@d.example"]);
    big.size = jkbase_common::mail_edge::MAX_MESSAGE_BYTES + 1;
    assert_eq!(code(authorize(&store, &big)), RefusalCode::TooLarge);
    big.size = 0;
    assert_eq!(code(authorize(&store, &big)), RefusalCode::TooLarge);
    let mut mk = req(&a, "hi@a.example.com", &["x@d.example"]);
    mk.stream = Stream::Marketing;
    assert_eq!(
        code(authorize(&store, &mk)),
        RefusalCode::BadList,
        "marketing names its list"
    );
    mk.list = Some("news".into());
    // Provisioned right after approval (both streams): until then, "not ready yet".
    assert_eq!(
        code(authorize(&store, &mk)),
        RefusalCode::NotApproved,
        "not provisioned"
    );
    let mut tx = req(&a, "hi@a.example.com", &["x@d.example"]);
    tx.list = Some("news".into());
    assert_eq!(
        code(authorize(&store, &tx)),
        RefusalCode::BadList,
        "lists are marketing's"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn daily_cap_counts_recipients_and_release_returns_them() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let fifty: Vec<String> = (0..50).map(|i| format!("u{i}@d.example")).collect();
    let fifty: Vec<&str> = fifty.iter().map(String::as_str).collect();
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(ok(authorize(&store, &req(&a, "hi@a.example.com", &fifty))).send_id);
    }
    assert_eq!(
        code(authorize(
            &store,
            &req(&a, "hi@a.example.com", &["x@d.example"])
        )),
        RefusalCode::RateLimited
    );
    // A release and a failure give their reservations back; a submit does not.
    assert_eq!(
        store.release_mail_send(&ids[0], NOW).unwrap(),
        ReportOutcome::Applied
    );
    assert_eq!(
        store.release_mail_send(&ids[0], NOW).unwrap(),
        ReportOutcome::AlreadyDone
    );
    assert_eq!(
        store.submitted_mail_send(&ids[0], "p0", NOW).unwrap(),
        ReportOutcome::Rejected
    );
    ok(authorize(&store, &req(&a, "hi@a.example.com", &fifty)));
    assert_eq!(
        code(authorize(
            &store,
            &req(&a, "hi@a.example.com", &["x@d.example"])
        )),
        RefusalCode::RateLimited
    );
    assert_eq!(
        store.fail_mail_send(&ids[1], "expired", NOW).unwrap(),
        ReportOutcome::Applied
    );
    ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["x@d.example"]),
    ));
    // Tomorrow (UTC) is a new day.
    ok(authorize_at(
        &store,
        &req(&a, "hi@a.example.com", &fifty),
        NOW + 86_400,
    ));
    // An admin ceiling above the default is reached only through warm-up.
    let mut q = store.get_quota("a").unwrap();
    q.mail_sent_per_day = 1000;
    store.set_quota("a", &q).unwrap();
    let day2 = NOW + 86_400;
    for _ in 0..3 {
        ok(authorize_at(
            &store,
            &req(&a, "hi@a.example.com", &fifty),
            day2,
        ));
    }
    assert_eq!(
        code(authorize_at(
            &store,
            &req(&a, "hi@a.example.com", &["x@d.example"]),
            day2
        )),
        RefusalCode::RateLimited
    );
    let week2 = NOW + 8 * 86_400;
    for _ in 0..8 {
        ok(authorize_at(
            &store,
            &req(&a, "hi@a.example.com", &fifty),
            week2,
        ));
    }
    assert_eq!(
        code(authorize_at(
            &store,
            &req(&a, "hi@a.example.com", &["x@d.example"]),
            week2
        )),
        RefusalCode::RateLimited
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn burst_is_asked_last_and_a_refusal_reserves_nothing() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let mut asked = 0;
    let mut deny = |_: &str| {
        asked += 1;
        false
    };
    let r = store
        .authorize_mail_send(
            &req(&a, "x@b.example", &["x@d.example"]),
            AuthorizeCtx {
                now: NOW,
                mail_suffix: SUFFIX,
                web_host: WEB_HOST,
                mailto: true,
                host_id: "",
                gateway: None,
                burst: &mut deny,
            },
        )
        .unwrap();
    assert_eq!(code(r), RefusalCode::FromNotAllowed);
    let r = store
        .authorize_mail_send(
            &req(&a, "hi@a.example.com", &["x@d.example"]),
            AuthorizeCtx {
                now: NOW,
                mail_suffix: SUFFIX,
                web_host: WEB_HOST,
                mailto: true,
                host_id: "",
                gateway: None,
                burst: &mut deny,
            },
        )
        .unwrap();
    assert_eq!(code(r), RefusalCode::RateLimited);
    assert_eq!(asked, 1);
    let o = store.get_mail_outbound("a").unwrap().unwrap();
    assert_eq!(
        store
            .mail_window_counts(&o.mail_id, Stream::Transactional, NOW)
            .unwrap()
            .1,
        0
    );
    assert!(store.list_mail_sends("a", 10, false).unwrap().is_empty());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn pauses_stop_new_sends_and_spooled_ones() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let r = req(&a, "hi@a.example.com", &["x@d.example"]);
    let queued = ok(authorize(&store, &r)).send_id;
    assert!(matches!(
        store.check_mail_send(&queued, SUFFIX).unwrap(),
        CheckResponse::Proceed { .. }
    ));
    store.set_global_mail_pause(true, "incident", NOW).unwrap();
    assert_eq!(code(authorize(&store, &r)), RefusalCode::Paused);
    assert!(matches!(
        store.check_mail_send(&queued, SUFFIX).unwrap(),
        CheckResponse::Hold { .. }
    ));
    store.set_global_mail_pause(false, "", NOW).unwrap();
    store
        .pause_mail_outbound("a", Some(Stream::Transactional), "abuse", NOW)
        .unwrap();
    assert_eq!(code(authorize(&store, &r)), RefusalCode::Paused);
    assert!(matches!(
        store.check_mail_send(&queued, SUFFIX).unwrap(),
        CheckResponse::Hold { .. }
    ));
    assert_eq!(
        store.unpause_mail_outbound("a", None, NOW).unwrap(),
        OutboundWrite::Done
    );
    store.pause_mail_outbound("a", None, "abuse", NOW).unwrap();
    assert_eq!(code(authorize(&store, &r)), RefusalCode::Paused);
    assert_eq!(
        store.unpause_mail_outbound("a", None, NOW).unwrap(),
        OutboundWrite::Done
    );
    assert_eq!(
        store.unpause_mail_outbound("a", None, NOW).unwrap(),
        OutboundWrite::Unchanged
    );
    assert!(matches!(
        store.check_mail_send(&queued, SUFFIX).unwrap(),
        CheckResponse::Proceed { .. }
    ));
    // A settled send, or one whose project lost its approval, is dropped.
    store.submitted_mail_send(&queued, "p1", NOW).unwrap();
    assert!(matches!(
        store.check_mail_send(&queued, SUFFIX).unwrap(),
        CheckResponse::Drop { .. }
    ));
    let other = ok(authorize(&store, &r)).send_id;
    store.delete_mail_outbound("a").unwrap();
    assert!(matches!(
        store.check_mail_send(&other, SUFFIX).unwrap(),
        CheckResponse::Drop { .. }
    ));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn submitted_meters_once_and_provider_ids_are_unique() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let s1 = ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["x@d.example", "y@d.example"]),
    ))
    .send_id;
    let s2 = ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["z@d.example"]),
    ))
    .send_id;
    assert_eq!(
        store.submitted_mail_send(&s1, "prov-1", NOW).unwrap(),
        ReportOutcome::Applied
    );
    assert_eq!(
        store.submitted_mail_send(&s1, "prov-1", NOW).unwrap(),
        ReportOutcome::AlreadyDone
    );
    assert_eq!(
        store.submitted_mail_send(&s1, "prov-2", NOW).unwrap(),
        ReportOutcome::Rejected
    );
    // Another send can't claim an id already recorded (it would re-attribute events).
    assert_eq!(
        store.submitted_mail_send(&s2, "prov-1", NOW).unwrap(),
        ReportOutcome::Rejected
    );
    assert_eq!(
        store.fail_mail_send(&s1, "late", NOW).unwrap(),
        ReportOutcome::Rejected
    );
    let mtd = store.sum_month_to_date("a", 0).unwrap();
    assert_eq!((mtd.mail_sent, mtd.mail_bytes), (2, 2000));
    let log = store.list_mail_sends("a", 10, false).unwrap();
    assert_eq!(log.len(), 2);
    assert!(store.list_mail_sends("a", 10, true).unwrap().is_empty());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_bandwidth_blocked_project_sends_nothing() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let mut status = crate::store::QuotaStatus {
        project_id: "a".into(),
        bandwidth_blocked: true,
        blocked_reason: Some("over".into()),
        blocked_at: NOW,
        blocked_month: 0,
    };
    store.save_quota_status(&status).unwrap();
    assert_eq!(
        code(authorize(
            &store,
            &req(&a, "hi@a.example.com", &["x@d.example"])
        )),
        RefusalCode::RateLimited
    );
    status.bandwidth_blocked = false;
    store.save_quota_status(&status).unwrap();
    ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["x@d.example"]),
    ));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_spooled_send_stops_when_its_domain_or_key_goes() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let r = req(&a, "hi@a.example.com", &["x@d.example"]);
    let queued = ok(authorize(&store, &r)).send_id;
    assert!(matches!(
        store.check_mail_send(&queued, SUFFIX).unwrap(),
        CheckResponse::Proceed { .. }
    ));
    // The project gives up the From domain while the send waits: it must not go out.
    assert!(store.remove_mail_domain("a", "a.example.com").unwrap());
    assert!(matches!(
        store.check_mail_send(&queued, SUFFIX).unwrap(),
        CheckResponse::Drop { .. }
    ));
    // A revoked key stops what it queued.
    let b = sender(&store, "b", "t2", "b.example.com");
    let queued = ok(authorize(
        &store,
        &req(&b, "hi@b.example.com", &["x@d.example"]),
    ))
    .send_id;
    let key_id = store.list_mail_keys("b").unwrap()[0].key_id.clone();
    assert!(store.delete_mail_key("b", &key_id).unwrap());
    assert!(matches!(
        store.check_mail_send(&queued, SUFFIX).unwrap(),
        CheckResponse::Drop { .. }
    ));
    let _ = std::fs::remove_file(&path);
}

impl Store {
    /// A suppression row as an event would leave it, for tests that don't need the send.
    pub(crate) fn put_test_suppression(
        &self,
        project_id: &str,
        address: &str,
        reason: SuppressionReason,
    ) {
        let mail_id = self.get_mail_outbound(project_id).unwrap().unwrap().mail_id;
        let s = Suppression {
            address: address.into(),
            reason,
            added_unix: NOW,
            send_id: "test-send".into(),
        };
        let txn = self.db.begin_write().unwrap();
        txn.open_table(MAIL_SUPPRESSION)
            .unwrap()
            .insert(
                crate::store::mail_sends::suppression_key(&mail_id, address).as_str(),
                serde_json::to_vec(&s).unwrap().as_slice(),
            )
            .unwrap();
        txn.commit().unwrap();
    }
}

/// A recipient suppressed while the send waits in the spool is taken off it for good; the rest
/// still go, and the cap, metering and events count only them.
#[test]
fn recipients_suppressed_while_queued_are_dropped() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let mail_id = store.get_mail_outbound("a").unwrap().unwrap().mail_id;
    let reserved = || {
        let w = store.mail_window_counts(&mail_id, Stream::Transactional, NOW);
        w.unwrap().1
    };
    let to = ["x@d.example", "y@d.example", "z@d.example"];
    let id = ok(authorize(&store, &req(&a, "hi@a.example.com", &to))).send_id;
    let proceed = |r: &[&str]| CheckResponse::Proceed {
        recipients: r.iter().map(|s| s.to_string()).collect(),
    };
    let check = |id: &str| store.check_mail_send(id, SUFFIX).unwrap();
    assert_eq!(check(&id), proceed(&to));
    assert_eq!(reserved(), 3);

    store.put_test_suppression("a", "x@d.example", SuppressionReason::HardBounce);
    store.put_test_suppression("a", "z@d.example", SuppressionReason::Complaint);
    // Asked twice (a retry, or an edge restart): the same answer, the reservation returned once.
    for _ in 0..2 {
        assert_eq!(check(&id), proceed(&["y@d.example"]));
        assert_eq!(reserved(), 1);
    }
    // Lifting it later doesn't put the recipient back on a send already cut down.
    let lifted = store.lift_mail_suppression("a", "x@d.example", LiftBy::Owner);
    assert!(matches!(lifted.unwrap(), SuppressionLift::Lifted(_)));
    assert_eq!(check(&id), proceed(&["y@d.example"]));

    store.submitted_mail_send(&id, "p1", NOW).unwrap();
    let mtd = store.sum_month_to_date("a", 0).unwrap();
    assert_eq!((mtd.mail_sent, mtd.mail_bytes), (1, 1000));
    let rec = store.get_mail_send(&id).unwrap().unwrap();
    assert_eq!(rec.recipients, ["y@d.example"]);
    assert_eq!(rec.suppressed, ["x@d.example", "z@d.example"]);

    // Nobody left: dropped, with the whole reservation returned exactly once.
    let id = ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["v@d.example", "w@d.example"]),
    ))
    .send_id;
    assert_eq!(reserved(), 3);
    store.put_test_suppression("a", "v@d.example", SuppressionReason::HardBounce);
    store.put_test_suppression("a", "w@d.example", SuppressionReason::HardBounce);
    for _ in 0..2 {
        assert!(matches!(check(&id), CheckResponse::Drop { .. }));
    }
    store.fail_mail_send(&id, "dropped", NOW).unwrap();
    assert_eq!(reserved(), 1);
    let _ = std::fs::remove_file(&path);
}

/// A paused send keeps its recipients: they are judged when it may actually go.
#[test]
fn a_held_send_is_not_cut_down() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let r = req(&a, "hi@a.example.com", &["x@d.example", "y@d.example"]);
    let id = ok(authorize(&store, &r)).send_id;
    store.put_test_suppression("a", "x@d.example", SuppressionReason::HardBounce);
    store.pause_mail_outbound("a", None, "abuse", NOW).unwrap();
    assert!(matches!(
        store.check_mail_send(&id, SUFFIX).unwrap(),
        CheckResponse::Hold { .. }
    ));
    let rec = store.get_mail_send(&id).unwrap().unwrap();
    assert_eq!((rec.recipients.len(), rec.suppressed.len()), (2, 0));
    let _ = std::fs::remove_file(&path);
}
