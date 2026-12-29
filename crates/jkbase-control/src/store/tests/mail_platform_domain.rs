//! Mail as the platform's own domain: one holder at a time, gone with the project, its owner or its
//! incarnation; for mailboxes and never for apps; and official names an operator's to give.

use super::mail::{added, key, variant};
use super::mail_inbound::{all, report};
use super::mail_send::{NOW, SUFFIX, authorize, code, ok, provision, req, sender};
use super::mailboxes::{FREE, ROOM, mbx};
use super::*;
use crate::mail::dkim::Selector;
use crate::mail::inbound::{AppOutcome, InboundEdge, InboundHost, inbound_router};
use crate::store::test_support::by;
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_edge::{CheckResponse, RefusalCode, Stream};
use jkbase_common::mail_inbound::{
    AcceptedRecipient, DeliverMeta, DeliverResponse, PATH_INBOUND_DELIVER, RcptReject, RcptResponse,
};
use jkbase_common::needs::PLATFORM_MAIL_DOMAIN;
use std::sync::Arc;
use tower::ServiceExt;

const APEX: &str = "jkbase.app";
const WEEK: u64 = 7 * 24 * 3600;

/// `a` of t1 and `b` of t2, both sending from a domain of their own, both with mailboxes.
fn two() -> (tempfile::TempDir, Store, String) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("c.redb")).unwrap();
    let app_key = sender(&s, "a", "t1", "a.example");
    sender(&s, "b", "t2", "b.example");
    for (p, t) in [("a", "t1"), ("b", "t2")] {
        s.enable_mailboxes(p, t, ROOM, NOW).unwrap();
    }
    (dir, s, app_key)
}

fn ask(dir: &tempfile::TempDir, s: &Store, project: &str) -> PlatformMailGrant {
    let file = dir.path().join(NEEDS_FILE);
    s.grant_platform_mail_domain(APEX, project, &file, NOW)
        .unwrap()
}

fn grant(dir: &tempfile::TempDir, s: &Store, project: &str) -> MailDomain {
    match ask(dir, s, project) {
        PlatformMailGrant::Granted(md) => md,
        r => panic!("{r:?}"),
    }
}

/// Granted to `a`, verified and known to the provider for every stream.
fn working() -> (tempfile::TempDir, Store, String, MailDomain) {
    let (d, s, app_key) = two();
    let md = grant(&d, &s, "a");
    let done = s.verify_mail_domain(&md, key(Selector::Jk1, "p"), NOW);
    assert_eq!(done.unwrap(), MailDomainWrite::Done);
    provision(&s, "a", APEX, &md.dom_id);
    let id = s.get_mail_outbound("a").unwrap().unwrap().mail_id;
    let mut p = s.get_mail_provisioned(&id).unwrap().unwrap();
    p.streams = Stream::ALL.to_vec();
    p.provider_paused = Stream::ALL.map(|s| (s, false)).into();
    s.put_mail_provisioned(&p).unwrap();
    (d, s, app_key, md)
}

fn holder(s: &Store) -> Option<String> {
    s.platform_mail_holder(APEX).unwrap().map(|m| m.project_id)
}

#[test]
fn one_project_at_a_time_and_only_an_approved_one() {
    let (d, s, _) = two();
    project(&s, "new", "t3");
    assert!(matches!(ask(&d, &s, "new"), PlatformMailGrant::NotApproved));
    assert!(matches!(
        ask(&d, &s, "nobody"),
        PlatformMailGrant::ProjectGone
    ));
    // A refusal leaves nothing, the need included.
    assert!(s.get_domain(APEX).unwrap().is_none() && s.needs().unwrap().is_empty());

    let md = grant(&d, &s, "a");
    assert!(matches!(ask(&d, &s, "a"), PlatformMailGrant::Already(m) if m.dom_id == md.dom_id));
    assert!(matches!(ask(&d, &s, "b"), PlatformMailGrant::HeldBy(p) if p == "a"));
    assert!(!s.withdraw_platform_mail_domain(APEX, "b", NOW).unwrap());
    assert_eq!(holder(&s).as_deref(), Some("a"));
    assert!(s.withdraw_platform_mail_domain(APEX, "a", NOW).unwrap());
    assert!(!s.withdraw_platform_mail_domain(APEX, "a", NOW).unwrap());
    assert!(s.get_domain(APEX).unwrap().is_none() && s.get_mail_domain(APEX).unwrap().is_none());
    // Fresh names in DNS: `a`'s records never point at `b`'s key.
    assert_ne!(grant(&d, &s, "b").dom_id, md.dom_id);
    let log = s.mailbox_changes("a", 10).unwrap();
    let what: Vec<_> = log.iter().map(|e| (&e.who[..], &e.what[..])).collect();
    assert_eq!(what[0], ("operator", "platform domain withdrawn"));
    assert_eq!(what[1], ("operator", "platform domain granted"));
}

#[test]
fn the_need_is_there_before_the_grant() {
    let (d, s, _) = two();
    let nowhere = d.path().join("no/such/needs");
    let r = s.grant_platform_mail_domain(APEX, "a", &nowhere, NOW);
    assert!(r.is_err());
    assert!(s.get_domain(APEX).unwrap().is_none() && s.get_mail_domain(APEX).unwrap().is_none());
    grant(&d, &s, "a");
    let file = std::fs::read_to_string(d.path().join(NEEDS_FILE)).unwrap();
    assert_eq!(
        file,
        "jkbase-needs v1\nplatform-mail-domain server\nend 1\n"
    );
    s.withdraw_platform_mail_domain(APEX, "a", NOW).unwrap();
    assert_eq!(s.needs().unwrap()[0].name, PLATFORM_MAIL_DOMAIN.name);
}

#[test]
fn the_sweep_keeps_it_and_no_listing_shows_it() {
    let (d, s, _) = two();
    let md = grant(&d, &s, "a");
    // Pending for months: its records are added by hand, when their owner says so.
    assert!(s.gc_mail_domains(NOW + 20 * WEEK).unwrap().is_empty());
    let done = s.verify_mail_domain(&md, key(Selector::Jk1, "p"), NOW);
    assert_eq!(done.unwrap(), MailDomainWrite::Done);
    assert!(s.gc_mail_domains(NOW + 20 * WEEK).unwrap().is_empty());
    let set = s.list_publishable_mail_domains().unwrap().domains;
    let ours: Vec<_> = set
        .iter()
        .map(|p| (&p.domain.domain[..], p.platform))
        .collect();
    assert_eq!(
        ours,
        [("a.example", false), ("b.example", false), (APEX, true)]
    );

    assert!(s.list_all_domains().unwrap().iter().all(|r| r.host != APEX));
    let of_a = s.list_domains_for_project("a").unwrap();
    assert!(of_a.iter().all(|r| r.host != APEX));
    s.purge_invalid_domain_rows().unwrap();
    assert_eq!(holder(&s).as_deref(), Some("a"));
}

/// The ordinary writers of domains can't make the row, take it over or make a mail domain of it.
#[test]
fn nothing_else_writes_it() {
    let (d, s, _) = two();
    let forged = DomainRecord {
        kind: DomainKind::PlatformMail,
        ..domain(APEX, "b", "t2", DomainStatus::Active)
    };
    assert!(s.claim_domain(&forged).is_err());
    assert!(s.claim_project_domain(&forged).is_err());
    assert!(s.save_domain(&forged).is_err());
    assert_eq!(
        variant(&s.add_mail_domain(APEX, "b", "t2", NOW).unwrap()),
        "NotEligible"
    );
    grant(&d, &s, "a");
    // Not even its holder, by the ordinary way.
    for (p, t) in [("a", "t1"), ("b", "t2")] {
        let r = s.add_mail_domain(APEX, p, t, NOW).unwrap();
        assert_eq!(variant(&r), "NotEligible");
        let row = domain(APEX, p, t, DomainStatus::Active);
        assert!(!s.claim_domain(&row).unwrap());
        assert_eq!(
            s.claim_project_domain(&row).unwrap(),
            ProjectDomainClaim::Taken
        );
    }
    // A row that is something else is never replaced.
    s.withdraw_platform_mail_domain(APEX, "a", NOW).unwrap();
    s.claim_domain(&domain(APEX, "b", "t2", DomainStatus::Active))
        .unwrap();
    assert!(matches!(ask(&d, &s, "a"), PlatformMailGrant::InTheWay));
    assert_eq!(holder(&s), None);
}

/// Deleted, given away, or deleted and made again by the same owner under the same name.
#[test]
fn it_dies_with_the_project_its_owner_and_its_incarnation() {
    // Given away.
    let (_d, s, _, md) = working();
    let mut p = s.get_project("a").unwrap().unwrap();
    p.tenant_id = Some("t2".into());
    let txn = s.db.begin_write().unwrap();
    txn.open_table(PROJECTS)
        .unwrap()
        .insert("a", serde_json::to_vec(&p).unwrap().as_slice())
        .unwrap();
    txn.commit().unwrap();
    assert!(!s.mail_domain_binding_valid(&md).unwrap() && holder(&s).is_none());

    // Made again, with what the deletion should have taken still there.
    let (d, s, _, md) = working();
    s.delete_project("a").unwrap();
    assert!(!s.mail_domain_binding_valid(&md).unwrap());
    project(&s, "a", "t1");
    assert!(!s.mail_domain_binding_valid(&md).unwrap() && holder(&s).is_none());
    let gone = s.gc_mail_domains(NOW).unwrap();
    assert!(gone.iter().any(|m| m.dom_id == md.dom_id));
    assert!(s.get_dkim_state(&md.dom_id).unwrap().is_none());
    // The row that is left stops nobody else.
    grant(&d, &s, "b");

    // The deletion takes all of it, and nobody else's.
    s.delete_all_mail_domains("a").unwrap();
    assert_eq!(holder(&s).as_deref(), Some("b"));
    s.delete_all_mail_domains("b").unwrap();
    assert!(s.get_domain(APEX).unwrap().is_none() && s.get_mail_domain(APEX).unwrap().is_none());
}

#[test]
fn people_send_from_it_and_apps_do_not() {
    let (_d, s, app_key, _) = working();
    s.add_mailbox("a", by("t1"), "jo@jkbase.app", None, FREE, NOW)
        .unwrap()
        .unwrap();
    let to = ["x@d.example".to_string()];
    let write = |project: &'static str, tenant: &'static str, from: &str| {
        let m = PersonalSend {
            project_id: project,
            tenant_id: tenant,
            mail_from: from,
            from,
            sender: None,
            recipients: &to,
            size: 1000,
        };
        s.authorize_personal_send(&m, SUFFIX, &mut |_| true, NOW)
            .unwrap()
    };
    let sent = ok(write("a", "t1", "jo@jkbase.app"));
    let proceeds = |id: &str| {
        let r = s.check_mail_send(id, SUFFIX, NOW).unwrap();
        matches!(r, CheckResponse::Proceed { .. })
    };
    assert!(proceeds(&sent.send_id));
    for from in [
        "jo@docs.jkbase.app",
        "al@jkbase.app",
        "postmaster@jkbase.app",
    ] {
        assert_eq!(
            code(write("a", "t1", from)),
            RefusalCode::FromNotAllowed,
            "{from}"
        );
    }
    // The app: neither as the mailbox, nor as a customer's host name.
    let app = |from: &str, sender: Option<&str>| {
        let mut r = req(&app_key, from, &["x@d.example"]);
        r.sender = sender.map(Into::into);
        authorize(&s, &r)
    };
    for from in ["jo@jkbase.app", "x@docs.jkbase.app", "x@bounce.jkbase.app"] {
        assert_eq!(code(app(from, None)), RefusalCode::FromNotAllowed);
        let as_sender = app("x@a.example", Some(from));
        assert_eq!(code(as_sender), RefusalCode::FromNotAllowed);
    }
    ok(app("x@a.example", None));
    // What waits stops with the grant.
    s.withdraw_platform_mail_domain(APEX, "a", NOW).unwrap();
    assert!(!proceeds(&sent.send_id));
}

/// No app and no catch-all gets the platform's mail. And as nothing takes mail for mailboxes yet, the live gate takes none at all.
#[test]
fn an_app_never_receives_for_it() {
    let (_d, s, _, md) = working();
    let jo = s.add_mailbox("a", by("t1"), "jo@jkbase.app", None, FREE, NOW);
    let jo = jo.unwrap().unwrap();
    s.mailbox_applied(&mbx(&s, "a"), &jo.id, jo.revision, "7")
        .unwrap();
    let unknown = RcptResponse::Reject {
        reason: RcptReject::UnknownDomain,
    };
    for to in ["jo@jkbase.app", "x@jkbase.app", "postmaster@jkbase.app"] {
        assert_eq!(s.mail_inbound_rcpt(to, NOW, &all).unwrap(), unknown);
        let to = [AcceptedRecipient {
            project_id: "a".into(),
            recipient: to.into(),
            mailbox: None,
        }];
        let r = s.reserve_mail_inbound("in_01", &to, NOW, &all).unwrap();
        assert!(!matches!(
            r,
            Some(jkbase_common::mail_inbound::InboundReserveResponse::Reserved)
        ));
    }
    assert!(!s.mail_domain_is_apps(&md).unwrap());
    let own = s.get_mail_domain("a.example").unwrap().unwrap();
    assert!(s.mail_domain_is_apps(&own).unwrap());

    // The table for mailboxes, not asked yet: exact addresses, and never "ask the app".
    let rcpt = |to: &str| s.mailbox_rcpt(to).unwrap();
    assert!(matches!(
        rcpt("jo+tag@jkbase.app"),
        MailboxRcpt::Take { .. }
    ));
    let nobody = MailboxRcpt::Reject(RcptReject::UnknownRecipient);
    assert_eq!(rcpt("postmaster@jkbase.app"), nobody);
    assert_eq!(
        rcpt("jo@docs.jkbase.app"),
        MailboxRcpt::Reject(RcptReject::UnknownDomain)
    );
    assert_eq!(rcpt("x@a.example"), MailboxRcpt::NotAMailbox);
    s.delete_mailbox_plane("a", NOW).unwrap();
    assert_eq!(rcpt("jo@jkbase.app"), nobody);
}

struct TakesAll;

#[async_trait::async_trait]
impl InboundHost for TakesAll {
    fn live_inbound(&self, _: &str) -> Option<MailInboundConfig> {
        all("")
    }
    async fn post_to_app(
        &self,
        _: &str,
        _: &str,
        _: Vec<(&'static str, String)>,
        _: axum::body::Bytes,
    ) -> AppOutcome {
        AppOutcome::Status(200)
    }
    fn mx_tls(&self) -> Option<(String, String)> {
        None
    }
}

/// Nor what was under way for an app when the domain became the platform's (an install that moved
/// to it): one copy reserved, one already queued.
#[tokio::test]
async fn an_app_loses_what_was_under_way() {
    let (_d, s, _, _) = working();
    let kind = |kind| {
        let mut row = s.get_domain(APEX).unwrap().unwrap();
        row.kind = kind;
        let txn = s.db.begin_write().unwrap();
        txn.open_table(DOMAINS)
            .unwrap()
            .insert(APEX, serde_json::to_vec(&row).unwrap().as_slice())
            .unwrap();
        txn.commit().unwrap();
    };
    let to = "x@jkbase.app";
    let (queued, reserved) = (report("in_01", "a", &[to]), report("in_02", "a", &[to]));
    kind(DomainKind::Custom);
    for r in [&queued, &reserved] {
        s.reserve_mail_inbound(&r.in_id, &r.recipients, NOW, &all)
            .unwrap()
            .unwrap();
    }
    assert!(s.record_mail_inbound_accepted(&queued, NOW, &all).unwrap());
    kind(DomainKind::PlatformMail);
    assert!(
        !s.record_mail_inbound_accepted(&reserved, NOW, &all)
            .unwrap()
    );

    let meta = DeliverMeta {
        mailbox: None,
        in_id: "in_01".into(),
        project_id: "a".into(),
        recipient: to.into(),
        envelope_from: "a@sender.test".into(),
        auth_results: "mx; spf=none".into(),
        remote_ip: "192.0.2.1".into(),
        body_sha256: jkbase_common::mail_inbound::sha256_hex(b"hi"),
        body_lost: false,
    };
    let body = [&serde_json::to_vec(&meta).unwrap()[..], b"\nhi"].concat();
    let edge = InboundEdge::new(s.clone(), Arc::new(TakesAll), SUFFIX);
    let req = axum::http::Request::post(PATH_INBOUND_DELIVER)
        .body(axum::body::Body::from(body))
        .unwrap();
    let r = inbound_router(Arc::new(edge)).oneshot(req).await.unwrap();
    let r = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
    let r: DeliverResponse = serde_json::from_slice(&r).unwrap();
    let DeliverResponse::Failed { reason } = r else {
        panic!("{r:?}")
    };
    assert_eq!(reason, "mail domain no longer this project's");
}

/// Taking it back works whatever state the project's own records are in.
#[test]
fn an_unreadable_plane_does_not_hold_it() {
    let (_d, s, _, _) = working();
    let txn = s.db.begin_write().unwrap();
    txn.open_table(MAILBOX_PLANE)
        .unwrap()
        .insert("a", &b"{"[..])
        .unwrap();
    txn.commit().unwrap();
    assert!(s.withdraw_platform_mail_domain(APEX, "a", NOW).unwrap());
    assert_eq!(holder(&s), None);
}

#[test]
fn official_names_are_an_operators_to_give() {
    let (d, s, _, _) = working();
    let operator = By {
        operator: true,
        ..by("t1")
    };
    let add = |who: By, a: &str| s.add_mailbox("a", who, a, None, FREE, NOW).unwrap();
    let aliases = |who: By, mailbox: &str, plus: &[&str], minus: &[&str]| {
        let own = |v: &[&str]| v.iter().map(|a| a.to_string()).collect();
        let c = MailboxChange {
            add_aliases: own(plus),
            remove_aliases: own(minus),
            ..Default::default()
        };
        s.change_mailbox("a", who, mailbox, &c, FREE, NOW).unwrap()
    };
    let holders = |a: &str| -> Vec<String> {
        let l = s.list_mailboxes("a").unwrap().unwrap();
        let has = l.into_iter().filter(|m| m.aliases.iter().any(|x| x == a));
        has.map(|m| m.address).collect()
    };
    let (jo, al) = ("jo@jkbase.app", "al@jkbase.app");
    // The first mailbox there doesn't get the roles, as it does on a customer's domain.
    assert_eq!(add(by("t1"), jo).unwrap().aliases, Vec::<String>::new());
    assert_eq!(add(by("t1"), "jo@a.example").unwrap().aliases.len(), 2);
    add(by("t1"), al).unwrap();
    for name in OFFICIAL_NAMES {
        let a = format!("{name}@jkbase.app");
        let no = Err(MailboxRefusal::OperatorOnly(a.clone()));
        assert_eq!(aliases(by("t1"), jo, &[&a], &[]), no);
        assert_eq!(
            aliases(by("t1"), jo, &[&a.to_uppercase()], &[]),
            no,
            "in any spelling"
        );
        if !["postmaster", "abuse"].contains(&name) {
            assert_eq!(add(by("t1"), &a), no);
        }
        aliases(operator, jo, &[&a], &[]).unwrap();
    }
    assert_eq!(s.mailbox_changes("a", 1).unwrap()[0].who, "operator");
    // On a customer's own domain they are only names.
    add(by("t1"), "admin@a.example").unwrap();

    let (post, admin) = ("postmaster@jkbase.app", "admin@jkbase.app");
    // The owner can't move one, nor does a deletion hand it to a neighbour.
    let no = Err(MailboxRefusal::OperatorOnly(post.into()));
    assert_eq!(aliases(by("t1"), al, &[post], &[]), no);
    s.delete_mailbox("a", by("t1"), jo, NOW).unwrap().unwrap();
    assert_eq!(holders(post), [jo]);
    s.restore_mailbox("a", by("t1"), jo, NOW).unwrap().unwrap();
    // It can be given up, and then only an operator gives it again.
    aliases(by("t1"), jo, &[], &[post, admin]).unwrap();
    assert!(holders(post).is_empty() && holders(admin).is_empty());
    let no = Err(MailboxRefusal::OperatorOnly(admin.into()));
    assert_eq!(aliases(by("t1"), jo, &[admin], &[]), no);

    // While nobody has the domain, nothing gives a role there for the next grant to find.
    s.delete_mailbox("a", by("t1"), al, NOW).unwrap().unwrap();
    s.withdraw_platform_mail_domain(APEX, "a", NOW).unwrap();
    s.restore_mailbox("a", by("t1"), al, NOW).unwrap().unwrap();
    aliases(by("t1"), jo, &[], &["abuse@jkbase.app"]).unwrap();
    assert!(holders(post).is_empty() && holders("abuse@jkbase.app").is_empty());
    let gone = MailboxRefusal::NotOurDomain(APEX.into());
    assert_eq!(add(operator, "x@jkbase.app"), Err(gone));
    grant(&d, &s, "a");
}

/// Names that came to be reserved: nobody new gets one, and who has one keeps it.
#[test]
fn reserved_labels_are_for_new_names_only() {
    let (_d, s, _) = two();
    for l in [
        "autoconfig",
        "autodiscover",
        "imap",
        "smtp",
        "bounce",
        "postmaster",
        "source",
        "admin",
        "security",
        "openpgpkey",
        "mta-sts",
    ] {
        assert!(!s.host_key_available(l).unwrap(), "{l}");
    }
    let old = domain("source", "a", "t1", DomainStatus::Active);
    assert!(s.claim_domain(&old).unwrap());
    let of_a = s.list_active_domains_for_project("a").unwrap();
    assert!(of_a.iter().any(|r| r.host == "source"));
}

/// What a build from before this makes of the row: a kind it doesn't know, so its sweep keeps the
/// keys; and of the ordinary rows nothing has changed.
#[test]
fn rows_as_other_builds_read_them() {
    let (_d, s, _, md) = working();
    let row = serde_json::to_value(s.get_domain(APEX).unwrap().unwrap()).unwrap();
    assert_eq!(row["kind"], "platformmail");
    let own = s.get_mail_domain("a.example").unwrap().unwrap();
    let text = serde_json::to_string(&own).unwrap();
    assert!(!text.contains("generation"), "{text}");
    // A newer build's status there is neither held, swept nor written over.
    let mut newer = row;
    newer["status"] = "frozen".into();
    let txn = s.db.begin_write().unwrap();
    txn.open_table(DOMAINS)
        .unwrap()
        .insert(APEX, newer.to_string().as_bytes())
        .unwrap();
    txn.commit().unwrap();
    assert!(s.gc_mail_domains(NOW).unwrap().is_empty());
    assert!(s.get_dkim_state(&md.dom_id).unwrap().is_some());
    let file = _d.path().join(NEEDS_FILE);
    let r = s.grant_platform_mail_domain(APEX, "b", &file, NOW).unwrap();
    assert!(matches!(r, PlatformMailGrant::InTheWay));
}

/// The caps on mail domains are for customers.
#[test]
fn caps_do_not_stop_it() {
    let (d, s, _) = two();
    for i in 1..Store::MAX_MAIL_DOMAINS_PER_PROJECT {
        let host = format!("d{i}.example");
        s.claim_domain(&domain(&host, "a", "t1", DomainStatus::Active))
            .unwrap();
        added(s.add_mail_domain(&host, "a", "t1", NOW).unwrap());
    }
    grant(&d, &s, "a");
}
