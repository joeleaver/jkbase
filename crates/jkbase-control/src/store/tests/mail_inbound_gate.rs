//! M4 inbound: the daily cap holds under parallel sessions (reserve before `250`), and a report
//! counts, meters and logs only what the server would take.

use super::mail_inbound::{all, inbound, receiver, report};
use super::mail_send::NOW;
use super::*;
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, InboundReserveResponse, RcptDefer, RcptResponse,
};

fn to(p: &str, rcpts: &[&str]) -> Vec<AcceptedRecipient> {
    rcpts
        .iter()
        .map(|r| AcceptedRecipient {
            project_id: p.into(),
            recipient: r.to_string(),
            mailbox: None,
        })
        .collect()
}

fn capped(store: &Store, p: &str, cap: u64) {
    let mut q = store.get_quota(p).unwrap();
    q.mail_received_per_day = cap;
    store.set_quota(p, &q).unwrap();
}

fn reserve(store: &Store, in_id: &str, rcpts: &[&str]) -> InboundReserveResponse {
    store
        .reserve_mail_inbound(in_id, &to("p1", rcpts), NOW, &all)
        .unwrap()
        .unwrap()
}

const CAPPED: InboundReserveResponse = InboundReserveResponse::Defer {
    reason: RcptDefer::DailyCap,
};

/// RCPT only reads the count, so every one of many parallel sessions passes it; the reserve
/// before `250` lets exactly the cap's worth through.
#[test]
fn parallel_sessions_cannot_overshoot_the_cap() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    capped(&store, "p1", 3);
    let sessions: Vec<String> = (0..8).map(|i| format!("in_{i:02x}")).collect();
    // Every session is past RCPT before any reaches the end of DATA.
    for _ in &sessions {
        assert!(matches!(
            store.mail_inbound_rcpt("a@acme.test", NOW, &all).unwrap(),
            RcptResponse::Accept { .. }
        ));
    }
    let answers: Vec<InboundReserveResponse> = std::thread::scope(|s| {
        let hs: Vec<_> = sessions
            .iter()
            .map(|id| s.spawn(|| reserve(&store, id, &["a@acme.test"])))
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let reserved = answers
        .iter()
        .filter(|a| **a == InboundReserveResponse::Reserved)
        .count();
    assert_eq!(reserved, 3, "{answers:?}");
    assert!(
        answers
            .iter()
            .all(|a| *a == InboundReserveResponse::Reserved || *a == CAPPED)
    );
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 3);
    // Each reserved message's report consumes its place: the count doesn't rise again.
    for (id, a) in sessions.iter().zip(&answers) {
        let ok = store
            .record_mail_inbound_accepted(&report(id, "p1", &["a@acme.test"]), NOW, &all)
            .unwrap();
        assert_eq!(ok, *a == InboundReserveResponse::Reserved, "{id}");
    }
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 3);
    assert_eq!(store.list_mail_inbound("p1", 10).unwrap().len(), 3);
}

/// A message is reserved whole or not at all; a retried reserve counts nothing twice; a release
/// gives the places back, once.
#[test]
fn reserve_is_all_or_nothing_idempotent_and_released() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    capped(&store, "p1", 2);
    assert_eq!(
        reserve(
            &store,
            "in_a1",
            &["a@acme.test", "b@acme.test", "c@acme.test"]
        ),
        CAPPED
    );
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 0);
    let two = ["a@acme.test", "A@acme.test"];
    assert_eq!(
        reserve(&store, "in_a2", &two),
        InboundReserveResponse::Reserved
    );
    assert_eq!(
        reserve(&store, "in_a2", &two),
        InboundReserveResponse::Reserved
    );
    assert_eq!(
        store.mail_received_today("p1", NOW).unwrap(),
        1,
        "one recipient, folded"
    );
    assert_eq!(store.release_mail_inbound("in_a2").unwrap(), 1);
    assert_eq!(store.release_mail_inbound("in_a2").unwrap(), 0);
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 0);
    // Malformed: never one the edge makes.
    assert!(
        store
            .reserve_mail_inbound("nope", &to("p1", &["a@acme.test"]), NOW, &all)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .reserve_mail_inbound("in_a3", &[], NOW, &all)
            .unwrap()
            .is_none()
    );
}

/// Reserve decides each recipient again: what RCPT would refuse now holds no place.
#[test]
fn reserve_decides_again() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    receiver(&store, "p2", "t2", "other.test");
    let only = |_: &str| Some(inbound(&["support"]));
    let unavailable = Some(InboundReserveResponse::Defer {
        reason: RcptDefer::Unavailable,
    });
    let ask = |p: &str, r: &str, live: &dyn Fn(&str) -> Option<MailInboundConfig>| {
        store
            .reserve_mail_inbound("in_b1", &to(p, &[r]), NOW, live)
            .unwrap()
    };
    assert_eq!(
        ask("p1", "nobody@acme.test", &only),
        unavailable,
        "not in the rules"
    );
    assert_eq!(
        ask("p1", "a@acme.test", &|_| None),
        unavailable,
        "inbound off"
    );
    assert_eq!(
        ask("p1", "a@other.test", &all),
        unavailable,
        "another project's domain"
    );
    assert_eq!(ask("p1", "a@nowhere.test", &all), unavailable, "not ours");
    store
        .save_quota_status(&QuotaStatus {
            project_id: "p1".into(),
            bandwidth_blocked: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        ask("p1", "support@acme.test", &only),
        unavailable,
        "blocked"
    );
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 0);
}

/// A report without a reservation (a compromised edge, or an older one) is decided in full and
/// needs room: it can't push a project's count past its cap, nor log or meter mail the project
/// doesn't take.
#[test]
fn an_unreserved_report_is_decided_in_full() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    capped(&store, "p1", 2);
    let only = |_: &str| Some(inbound(&["support"]));
    let rec = |id: &str, r: &str, live: &dyn Fn(&str) -> Option<MailInboundConfig>| {
        store
            .record_mail_inbound_accepted(&report(id, "p1", &[r]), NOW, live)
            .unwrap()
    };
    assert!(!rec("in_c1", "nobody@acme.test", &only), "not in the rules");
    assert!(!rec("in_c2", "support@acme.test", &|_| None), "inbound off");
    assert!(rec("in_c3", "support@acme.test", &only));
    assert!(rec("in_c4", "support@acme.test", &only));
    assert!(!rec("in_c5", "support@acme.test", &only), "over the cap");
    // A refused report writes nothing: the count, the ledger and the meter are the two above.
    assert_eq!(store.mail_received_today("p1", NOW).unwrap(), 2);
    assert_eq!(store.list_mail_inbound("p1", 10).unwrap().len(), 2);
    assert_eq!(store.sum_month_to_date("p1", 0).unwrap().mail_received, 2);
    // Next day, room again; but not while the project is blocked.
    store
        .save_quota_status(&QuotaStatus {
            project_id: "p1".into(),
            bandwidth_blocked: true,
            ..Default::default()
        })
        .unwrap();
    let tomorrow = report("in_c6", "p1", &["support@acme.test"]);
    assert!(
        !store
            .record_mail_inbound_accepted(&tomorrow, NOW + 86_400, &only)
            .unwrap()
    );
}

/// The ledger's envelope fields are checked, not trusted: the address is the edge's claim.
#[test]
fn ledger_fields_are_validated() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    let with = |from: &str, ip: &str| {
        let mut r = report("in_d1", "p1", &["a@acme.test"]);
        r.envelope_from = from.into();
        r.remote_ip = ip.into();
        store.record_mail_inbound_accepted(&r, NOW, &all).unwrap()
    };
    assert!(!with("a@b.test\r\nX-Evil: 1", "192.0.2.1"));
    assert!(!with(&format!("{}@b.test", "a".repeat(300)), "192.0.2.1"));
    assert!(!with("a@b.test", "not-an-ip"));
    assert!(!with("a@b.test", "192.0.2.1; drop"));
    assert!(store.list_mail_inbound("p1", 10).unwrap().is_empty());
    // An IPv6 peer is stored canonical.
    assert!(with("", "2001:DB8:0:0::1"));
    assert_eq!(
        store.list_mail_inbound("p1", 10).unwrap()[0].remote_ip,
        "2001:db8::1"
    );
}

/// A reservation the edge never consumed nor released outlives the retry window by a day, then
/// goes (its place stays counted); teardown drops a project's.
#[test]
fn stale_reservations_are_collected() {
    let (store, _p) = tmp_db();
    receiver(&store, "p1", "t1", "acme.test");
    assert_eq!(
        reserve(&store, "in_e1", &["a@acme.test"]),
        InboundReserveResponse::Reserved
    );
    assert_eq!(store.gc_mail_inbound(NOW + 86_400).unwrap(), 0);
    assert_eq!(store.gc_mail_inbound(NOW + 5 * 86_400).unwrap(), 1);
    assert_eq!(store.release_mail_inbound("in_e1").unwrap(), 0);
    assert_eq!(
        reserve(&store, "in_e2", &["a@acme.test"]),
        InboundReserveResponse::Reserved
    );
    store.delete_mail_inbound("p1").unwrap();
    assert_eq!(store.release_mail_inbound("in_e2").unwrap(), 0);
}
