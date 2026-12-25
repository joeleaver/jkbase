//! M4 inbound: the RCPT-time gate (P0-MAIL-3), the idempotent ledger, the daily cap, the signing
//! secret and teardown.

use super::mail_send::{NOW, dkim};
use super::*;
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, AcceptedReport, RcptDefer, RcptReject, RcptResponse,
};

pub(super) fn inbound(patterns: &[&str]) -> MailInboundConfig {
    MailInboundConfig {
        route: "/_mail/in".into(),
        recipients: patterns.iter().map(|s| s.to_string()).collect(),
    }
}

/// Project `p` of tenant `t` with a verified custom domain `host` that is also its mail domain.
pub(super) fn receiver(store: &Store, p: &str, t: &str, host: &str) {
    project(store, p, t);
    assert!(
        store
            .claim_domain(&domain(host, p, t, DomainStatus::Active))
            .unwrap()
    );
    store.approve_mail(p, "", NOW).unwrap();
    let md = match store.add_mail_domain(host, p, t, NOW).unwrap() {
        MailDomainAdd::Added(md) => md,
        _ => panic!("add"),
    };
    assert_eq!(
        store.verify_mail_domain(&md, dkim(), NOW).unwrap(),
        MailDomainWrite::Done
    );
}

/// Live rules taking every local part.
pub(super) fn all(_: &str) -> Option<MailInboundConfig> {
    Some(inbound(&["*"]))
}

fn rcpt(store: &Store, addr: &str, cfg: Option<MailInboundConfig>) -> RcptResponse {
    store
        .mail_inbound_rcpt(addr, NOW, &move |_| cfg.clone())
        .unwrap()
}

pub(super) fn report(in_id: &str, p: &str, rcpts: &[&str]) -> AcceptedReport {
    AcceptedReport {
        in_id: in_id.into(),
        envelope_from: "a@sender.test".into(),
        remote_ip: "192.0.2.1".into(),
        size: 1000,
        recipients: rcpts
            .iter()
            .map(|r| AcceptedRecipient {
                project_id: p.into(),
                recipient: r.to_string(),
                mailbox: None,
            })
            .collect(),
        received_unix: NOW,
    }
}

#[test]
fn rcpt_gate_decisions() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    let cfg = Some(inbound(&["support", "team-*"]));

    match rcpt(&store, "Support@ACME.test", cfg.clone()) {
        RcptResponse::Accept {
            project_id,
            domain,
            tenant,
            ..
        } => {
            assert_eq!(project_id, "p1");
            assert_eq!(domain, "acme.test");
            assert_eq!(tenant, "t1", "the edge's fairness key is the owner");
        }
        r => panic!("{r:?}"),
    }
    assert!(matches!(
        rcpt(&store, "team-eu@acme.test", cfg.clone()),
        RcptResponse::Accept { .. }
    ));
    for (addr, want) in [
        // No trailing dot: the one canonical form has none.
        ("team-eu@acme.test.", RcptReject::BadAddress),
        ("billing@acme.test", RcptReject::UnknownRecipient),
        ("support@other.test", RcptReject::UnknownDomain),
        ("\"sup port\"@acme.test", RcptReject::BadAddress),
        ("support", RcptReject::BadAddress),
        ("@acme.test", RcptReject::BadAddress),
        ("support@localhost", RcptReject::BadAddress),
    ] {
        match rcpt(&store, addr, cfg.clone()) {
            RcptResponse::Reject { reason } => assert_eq!(reason, want, "{addr}"),
            r => panic!("{addr}: {r:?}"),
        }
    }
    // Inbound not in the live deployment: the domain is known, the recipient isn't.
    assert!(matches!(
        rcpt(&store, "support@acme.test", None),
        RcptResponse::Reject {
            reason: RcptReject::UnknownRecipient
        }
    ));
}

#[test]
fn rcpt_refused_once_custom_domain_leaves() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    assert!(store.remove_domain("acme.test").unwrap());
    assert!(matches!(
        rcpt(&store, "support@acme.test", Some(inbound(&["*"]))),
        RcptResponse::Reject {
            reason: RcptReject::UnknownDomain
        }
    ));
}

#[test]
fn rcpt_defers_blocked_and_capped() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    let cfg = Some(inbound(&["*"]));
    let mut q = store.get_quota("p1").unwrap();
    q.mail_received_per_day = 2;
    store.set_quota("p1", &q).unwrap();

    assert!(
        store
            .record_mail_inbound_accepted(
                &report("in_01", "p1", &["a@acme.test", "b@acme.test"]),
                NOW,
                &all
            )
            .unwrap()
    );
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 2);
    assert!(matches!(
        rcpt(&store, "c@acme.test", cfg.clone()),
        RcptResponse::Defer {
            reason: RcptDefer::DailyCap
        }
    ));
    // Next UTC day: room again.
    assert!(matches!(
        store
            .mail_inbound_rcpt("c@acme.test", NOW + 86_400, &|_| cfg.clone())
            .unwrap(),
        RcptResponse::Accept { .. }
    ));

    store
        .save_quota_status(&QuotaStatus {
            project_id: "p1".into(),
            bandwidth_blocked: true,
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(
        rcpt(&store, "c@acme.test", cfg),
        RcptResponse::Defer {
            reason: RcptDefer::Unavailable
        }
    ));
}

#[test]
fn accepted_is_idempotent_and_meters_once() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    let r = report("in_0a", "p1", &["a@acme.test", "b@acme.test"]);
    assert!(store.record_mail_inbound_accepted(&r, NOW, &all).unwrap());
    assert!(store.record_mail_inbound_accepted(&r, NOW, &all).unwrap());
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 2);
    let mtd = store.sum_month_to_date("p1", 0).unwrap();
    assert_eq!(mtd.mail_received, 2);
    assert_eq!(mtd.mail_received_bytes, 2000);
    assert_eq!(mtd.mail_bytes, 0, "inbound isn't provider bandwidth");

    let log = store.list_mail_inbound("p1", 10).unwrap();
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|r| r.state == InboundState::Queued));

    // Malformed reports are refused outright.
    for bad in [
        report("nope", "p1", &["a@acme.test"]),
        report("in_zz", "p1", &["a@acme.test"]),
        report("in_01", "p1", &[]),
        // Not this project's domain: can't be metered against it.
        report("in_02", "p1", &["a@other.test"]),
        report("in_03", "p2", &["a@acme.test"]),
    ] {
        assert!(!store.record_mail_inbound_accepted(&bad, NOW, &all).unwrap());
    }
}

#[test]
fn settle_moves_queued_once() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    store
        .record_mail_inbound_accepted(&report("in_0b", "p1", &["A@acme.test"]), NOW, &all)
        .unwrap();
    let got = store
        .get_mail_inbound("in_0b", "p1", "a@acme.test")
        .unwrap()
        .unwrap();
    assert_eq!(got.recipient, "A@acme.test");
    assert_eq!(
        store
            .settle_mail_inbound(
                "in_0b",
                "p1",
                "a@acme.test",
                InboundState::Delivered { at: NOW }
            )
            .unwrap(),
        InboundSettle::Applied
    );
    assert_eq!(
        store
            .settle_mail_inbound(
                "in_0b",
                "p1",
                "a@acme.test",
                InboundState::Failed {
                    reason: "x".into(),
                    at: NOW
                }
            )
            .unwrap(),
        InboundSettle::AlreadyDone
    );
    assert_eq!(
        store
            .settle_mail_inbound(
                "in_0b",
                "p2",
                "a@acme.test",
                InboundState::Delivered { at: NOW }
            )
            .unwrap(),
        InboundSettle::Unknown
    );
}

#[test]
fn secret_is_sticky_and_teardown_drops_everything() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    receiver(&store, "p10", "t1", "x.test");
    let s = store.mail_inbound_secret("p1").unwrap();
    assert!(s.starts_with("jkms_") && s.len() > 40);
    assert_eq!(store.mail_inbound_secret("p1").unwrap(), s);
    assert_ne!(store.mail_inbound_secret("p2").unwrap(), s);
    store
        .record_mail_inbound_accepted(&report("in_0c", "p1", &["a@acme.test"]), NOW, &all)
        .unwrap();
    store
        .record_mail_inbound_accepted(&report("in_0d", "p10", &["a@x.test"]), NOW, &all)
        .unwrap();

    store.delete_mail_inbound("p1").unwrap();
    assert_eq!(store.get_mail_inbound_secret("p1").unwrap(), None);
    assert!(store.list_mail_inbound("p1", 10).unwrap().is_empty());
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 0);
    // A project whose id extends p1's is untouched.
    assert_eq!(store.list_mail_inbound("p10", 10).unwrap().len(), 1);
}

#[test]
fn gc_drops_old_rows_and_days() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    store
        .record_mail_inbound_accepted(&report("in_0e", "p1", &["a@acme.test"]), NOW, &all)
        .unwrap();
    assert_eq!(store.gc_mail_inbound(NOW + 86_400).unwrap(), 0);
    let later = NOW + INBOUND_RETENTION_SECS + 1;
    // One row plus its day counter.
    assert_eq!(store.gc_mail_inbound(later).unwrap(), 2);
    assert!(store.list_mail_inbound("p1", 10).unwrap().is_empty());
}

/// One mailbox is one row however it is spelled: a U-label and its A-label (and case) are the
/// same recipient, delivered and counted once.
#[test]
fn ledger_rows_are_keyed_by_the_canonical_recipient() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "xn--bcher-kva.de");
    let r = report(
        "in_0b",
        "p1",
        &[
            "info@bücher.de",
            "INFO@xn--bcher-kva.de",
            "\"info\"@BÜCHER.de",
        ],
    );
    assert!(store.record_mail_inbound_accepted(&r, NOW, &all).unwrap());
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 1);
    assert_eq!(store.list_mail_inbound("p1", 10).unwrap().len(), 1);
    assert!(
        store
            .get_mail_inbound("in_0b", "p1", "info@xn--bcher-kva.de")
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .settle_mail_inbound(
                "in_0b",
                "p1",
                "Info@Bücher.de",
                InboundState::Delivered { at: NOW }
            )
            .unwrap(),
        InboundSettle::Applied
    );
}
