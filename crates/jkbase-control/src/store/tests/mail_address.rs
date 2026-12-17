//! One canonical form per address in the outbound gate (`mail_address`): the server re-derives
//! it, so a re-spelled address can't dodge suppression and the provider's events for it match.

use super::mail_send::*;
use super::*;
use jkbase_common::mail_edge::{EventOutcome, ProviderEventKind, RefusalCode, Stream};

const FROM: &str = "hi@a.example.com";

fn hard_bounce(n: &str, provider_id: &str, who: &str) -> jkbase_common::mail_edge::ProviderEvent {
    event(
        n,
        provider_id,
        ProviderEventKind::Bounce {
            permanent: true,
            recipients: vec![who.into()],
        },
    )
}

/// A quoted local part is the same mailbox: its send is recorded canonically, so the provider's
/// bounce (which names it unquoted) suppresses and counts, and no spelling gets past it.
#[test]
fn a_quoted_spelling_neither_dodges_suppression_nor_loses_its_bounce() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let s = ok(authorize(&store, &req(&a, FROM, &["\"X\"@D.example"]))).send_id;
    assert_eq!(
        store.get_mail_send(&s).unwrap().unwrap().recipients,
        vec!["x@d.example"]
    );
    store
        .submitted_mail_send(&s, "\"X\"@D.example", "prov-a", NOW)
        .unwrap();
    assert_eq!(
        store
            .apply_mail_event(&hard_bounce("n1", "prov-a", "x@d.example"), NOW)
            .unwrap()
            .outcome,
        EventOutcome::Applied
    );
    let sup = store.list_mail_suppressions("a").unwrap();
    assert_eq!(
        sup.iter().map(|s| s.address.as_str()).collect::<Vec<_>>(),
        vec!["x@d.example"]
    );
    let o = store.get_mail_outbound("a").unwrap().unwrap();
    let counts = store
        .mail_window_counts(&o.mail_id, Stream::Transactional, NOW)
        .unwrap()
        .0;
    assert_eq!(counts.hard_bounces, 1);
    for spelling in ["x@d.example", "\"x\"@d.example", "\"X\"@D.EXAMPLE"] {
        assert_eq!(
            code(authorize(&store, &req(&a, FROM, &[spelling]))),
            RefusalCode::Suppressed,
            "{spelling}"
        );
    }
    // The owner lifts it under any spelling.
    assert!(matches!(
        store
            .lift_mail_suppression("a", "\"x\"@d.example", LiftBy::Owner)
            .unwrap(),
        SuppressionLift::Lifted(_)
    ));
    let _ = std::fs::remove_file(&path);
}

/// A U-label domain is its A-label: one recipient, one suppression.
#[test]
fn a_unicode_domain_is_its_a_label() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let s = ok(authorize(
        &store,
        &req(&a, FROM, &["x@bücher.de", "x@xn--bcher-kva.de"]),
    ))
    .send_id;
    assert_eq!(
        store.get_mail_send(&s).unwrap().unwrap().recipients,
        vec!["x@xn--bcher-kva.de"]
    );
    store
        .submitted_mail_send(&s, "x@BÜCHER.de", "prov-a", NOW)
        .unwrap();
    store
        .apply_mail_event(&hard_bounce("n1", "prov-a", "x@BÜCHER.de"), NOW)
        .unwrap();
    assert_eq!(
        code(authorize(&store, &req(&a, FROM, &["x@xn--bcher-kva.de"]))),
        RefusalCode::Suppressed
    );
    let _ = std::fs::remove_file(&path);
}

/// The server refuses what has no canonical form itself, whatever the edge let through.
#[test]
fn the_server_refuses_addresses_with_no_canonical_form() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    for bad in ["x@d.example.", "\"x y\"@d.example", "x..y@d.example", "x@d"] {
        assert_eq!(
            code(authorize(&store, &req(&a, FROM, &[bad]))),
            RefusalCode::BadRecipients,
            "{bad}"
        );
    }
    assert_eq!(
        code(authorize(
            &store,
            &req(&a, "hi@a.example.com.", &["x@d.example"])
        )),
        RefusalCode::FromNotAllowed
    );
    let mut r = req(&a, FROM, &["x@d.example"]);
    r.sender = Some("\"hi there\"@a.example.com".into());
    assert_eq!(code(authorize(&store, &r)), RefusalCode::FromNotAllowed);
    // The From is recorded canonically too.
    let s = ok(authorize(
        &store,
        &req(&a, "\"Hi\"@A.example.com", &["x@d.example"]),
    ))
    .send_id;
    assert_eq!(store.get_mail_send(&s).unwrap().unwrap().from, FROM);
    let _ = std::fs::remove_file(&path);
}
