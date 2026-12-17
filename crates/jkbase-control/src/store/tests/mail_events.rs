//! M2 provider events: attribution through the provider id (P0-MAIL-9), suppression, the
//! reputation gate (§4(f)) and the retention sweep (§4(j)).

use super::mail_copies::submit_each;
use super::mail_send::*;
use super::*;
use jkbase_common::mail_edge::{EventOutcome, ProviderEventKind, RefusalCode, Stream};

#[test]
fn events_attribute_through_the_provider_id_and_count_once() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let _b = sender(&store, "b", "t2", "b.example.com");
    let s = ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["x@d.example", "y@d.example"]),
    ))
    .send_id;
    for (to, id) in [("x@d.example", "prov-a"), ("y@d.example", "prov-y")] {
        store.submitted_mail_send(&s, to, id, NOW).unwrap();
    }
    let bounce = |n: &str, who: &[&str]| {
        event(
            n,
            "prov-a",
            ProviderEventKind::Bounce {
                permanent: true,
                recipients: who.iter().map(|s| s.to_string()).collect(),
            },
        )
    };
    // A recipient that wasn't on the send is ignored (no forged suppression of third parties).
    assert_eq!(
        store
            .apply_mail_event(&bounce("n1", &["X@D.example", "victim@else.example"]), NOW)
            .unwrap()
            .outcome,
        EventOutcome::Applied
    );
    let sup = store.list_mail_suppressions("a").unwrap();
    assert_eq!(
        sup.iter().map(|s| s.address.as_str()).collect::<Vec<_>>(),
        vec!["x@d.example"]
    );
    // Replays: the same notification, and a new notification for the same (kind, recipient).
    assert_eq!(
        store
            .apply_mail_event(&bounce("n1", &["x@d.example"]), NOW)
            .unwrap()
            .outcome,
        EventOutcome::Duplicate
    );
    store
        .apply_mail_event(&bounce("n2", &["x@d.example"]), NOW)
        .unwrap();
    let o = store.get_mail_outbound("a").unwrap().unwrap();
    assert_eq!(
        store
            .mail_window_counts(&o.mail_id, Stream::Transactional, NOW)
            .unwrap()
            .0
            .hard_bounces,
        1
    );
    // Unknown provider ids are dropped; another project's suppression list is untouched.
    assert_eq!(
        store
            .apply_mail_event(
                &event(
                    "n3",
                    "prov-zz",
                    ProviderEventKind::Complaint {
                        recipients: vec!["x@d.example".into()]
                    }
                ),
                NOW
            )
            .unwrap()
            .outcome,
        EventOutcome::Unknown
    );
    assert!(store.list_mail_suppressions("b").unwrap().is_empty());
    // The suppressed address is refused; the owner can lift it.
    assert_eq!(
        code(authorize(
            &store,
            &req(&a, "hi@a.example.com", &["x@d.example"])
        )),
        RefusalCode::Suppressed
    );
    assert!(matches!(
        store
            .lift_mail_suppression("a", "X@d.example", LiftBy::Owner)
            .unwrap(),
        SuppressionLift::Lifted(_)
    ));
    ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["x@d.example"]),
    ));
    // A transient bounce suppresses nothing.
    store
        .apply_mail_event(
            &event(
                "n4",
                "prov-y",
                ProviderEventKind::Bounce {
                    permanent: false,
                    recipients: vec!["y@d.example".into()],
                },
            ),
            NOW,
        )
        .unwrap();
    assert!(store.list_mail_suppressions("a").unwrap().is_empty());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_gate_pauses_only_the_stream_and_restarts_warmup() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let b = sender(&store, "b", "t2", "b.example.com");
    let mut q = store.get_quota("a").unwrap();
    q.mail_sent_per_day = 1000;
    store.set_quota("a", &q).unwrap();
    let fifty: Vec<String> = (0..50).map(|i| format!("u{i}@d.example")).collect();
    let fifty: Vec<&str> = fifty.iter().map(String::as_str).collect();
    let mut provider_ids = Vec::new();
    for i in 0..2 {
        let s = ok(authorize(&store, &req(&a, "hi@a.example.com", &fifty))).send_id;
        submit_each(&store, &s, &format!("prov-{i}"));
        provider_ids.push(format!("prov-{i}"));
    }
    // 3 of 100 hard-bounce: at the threshold, not over it.
    for (n, who) in ["u0@d.example", "u1@d.example", "u2@d.example"]
        .iter()
        .enumerate()
    {
        let ev = event(
            &format!("b{n}"),
            &format!("prov-0:{who}"),
            ProviderEventKind::Bounce {
                permanent: true,
                recipients: vec![who.to_string()],
            },
        );
        assert_eq!(store.apply_mail_event(&ev, NOW + 60).unwrap().paused, None);
    }
    let ev = event(
        "b3",
        "prov-1:u3@d.example",
        ProviderEventKind::Bounce {
            permanent: true,
            recipients: vec!["u3@d.example".into()],
        },
    );
    assert_eq!(
        store.apply_mail_event(&ev, NOW + 60).unwrap().paused,
        Some(("a".to_string(), Stream::Transactional))
    );
    let o = store.get_mail_outbound("a").unwrap().unwrap();
    assert_eq!(
        o.stream_paused.get(&Stream::Transactional).unwrap().cause,
        PauseCause::GateBounces
    );
    assert!(
        o.paused.is_none(),
        "the gate pauses the stream, not the project"
    );
    assert_eq!(o.warmup_start, NOW + 60);
    assert_eq!(
        code(authorize(
            &store,
            &req(&a, "hi@a.example.com", &["new@d.example"])
        )),
        RefusalCode::Paused
    );
    // P0-MAIL-6: another project's sending is untouched.
    ok(authorize(
        &store,
        &req(&b, "hi@b.example.com", &["new@d.example"]),
    ));
    assert!(
        store
            .get_mail_outbound("b")
            .unwrap()
            .unwrap()
            .stream_paused
            .is_empty()
    );
    // Another bounce doesn't re-pause.
    let ev = event(
        "b4",
        "prov-1",
        ProviderEventKind::Bounce {
            permanent: true,
            recipients: vec!["u4@d.example".into()],
        },
    );
    assert_eq!(store.apply_mail_event(&ev, NOW + 60).unwrap().paused, None);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn retention_sweep_drops_old_rows() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let s = ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["x@d.example"]),
    ))
    .send_id;
    store
        .submitted_mail_send(&s, "x@d.example", "prov-old", NOW)
        .unwrap();
    store
        .apply_mail_event(
            &event(
                "n1",
                "prov-old",
                ProviderEventKind::Complaint {
                    recipients: vec!["x@d.example".into()],
                },
            ),
            NOW,
        )
        .unwrap();
    assert_eq!(store.gc_mail_ledger(NOW + 60).unwrap(), 0);
    let later = NOW + SEND_RETENTION_SECS + 86_400;
    assert!(store.gc_mail_ledger(later).unwrap() >= 3);
    assert!(store.get_mail_send(&s).unwrap().is_none());
    assert!(store.list_mail_sends("a", 10, false).unwrap().is_empty());
    // The provider id went with the send: a late event is Unknown, not misattributed.
    let late = store
        .apply_mail_event(
            &event(
                "n2",
                "prov-old",
                ProviderEventKind::Delivery { recipients: vec![] },
            ),
            later,
        )
        .unwrap();
    assert_eq!(late.outcome, EventOutcome::Unknown);
    // Suppressions stay until the owner lifts them or the project goes.
    assert_eq!(store.list_mail_suppressions("a").unwrap().len(), 1);
    store.delete_mail_outbound("a").unwrap();
    assert!(store.list_mail_suppressions("a").unwrap().is_empty());
    let _ = std::fs::remove_file(&path);
}

/// An event that beats the edge's `submitted` report is `Unknown` and marks nothing seen, so the
/// same notification applies once `submitted` lands (before, its id was committed as seen and the
/// retry came back `Duplicate`: the bounce was lost).
#[test]
fn an_event_before_submitted_is_not_marked_seen() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let s = ok(authorize(
        &store,
        &req(&a, "hi@a.example.com", &["x@d.example"]),
    ))
    .send_id;
    let ev = event(
        "n-early",
        "prov-early",
        ProviderEventKind::Bounce {
            permanent: true,
            recipients: vec!["x@d.example".into()],
        },
    );
    assert_eq!(
        store.apply_mail_event(&ev, NOW).unwrap().outcome,
        EventOutcome::Unknown
    );
    store
        .submitted_mail_send(&s, "x@d.example", "prov-early", NOW)
        .unwrap();
    assert_eq!(
        store.apply_mail_event(&ev, NOW).unwrap().outcome,
        EventOutcome::Applied
    );
    assert_eq!(store.list_mail_suppressions("a").unwrap().len(), 1);
    assert_eq!(
        store.apply_mail_event(&ev, NOW).unwrap().outcome,
        EventOutcome::Duplicate
    );
    let _ = std::fs::remove_file(&path);
}

/// A complaint is the recipient's "no": the owner can't lift it, an admin can. A complaint about
/// an address that had already bounced takes the row over, and a later bounce doesn't give it back.
#[test]
fn only_an_admin_lifts_a_complaint() {
    let (store, path) = tmp_db();
    let a = sender(&store, "a", "t1", "a.example.com");
    let to = ["x@d.example", "y@d.example"];
    for prov in ["prov-1", "prov-2"] {
        let s = ok(authorize(&store, &req(&a, "hi@a.example.com", &to))).send_id;
        submit_each(&store, &s, prov);
    }
    let bounce = |n: &str, prov: &str, who: &str| {
        let recipients = vec![who.to_string()];
        let kind = ProviderEventKind::Bounce {
            permanent: true,
            recipients,
        };
        store
            .apply_mail_event(&event(n, &format!("{prov}:{who}"), kind), NOW)
            .unwrap();
    };
    let complain = |n: &str, prov: &str, who: &str| {
        let recipients = vec![who.to_string()];
        let kind = ProviderEventKind::Complaint { recipients };
        store
            .apply_mail_event(&event(n, &format!("{prov}:{who}"), kind), NOW)
            .unwrap();
    };
    let lift = |who: &str, by| store.lift_mail_suppression("a", who, by).unwrap();
    let refused = |who: &str| {
        code(authorize(&store, &req(&a, "hi@a.example.com", &[who]))) == RefusalCode::Suppressed
    };

    // x bounces, then complains; y complains, then bounces.
    bounce("n1", "prov-1", "x@d.example");
    complain("n2", "prov-1", "x@d.example");
    complain("n3", "prov-1", "y@d.example");
    bounce("n4", "prov-2", "y@d.example");
    for who in to {
        assert!(
            matches!(lift(who, LiftBy::Owner), SuppressionLift::AdminOnly),
            "{who}"
        );
        assert!(refused(who), "{who} stays suppressed");
        match lift(who, LiftBy::Admin) {
            SuppressionLift::Lifted(s) => assert_eq!(s.reason, SuppressionReason::Complaint),
            other => panic!("{who}: {other:?}"),
        }
        assert!(matches!(
            lift(who, LiftBy::Admin),
            SuppressionLift::NotSuppressed
        ));
        ok(authorize(&store, &req(&a, "hi@a.example.com", &[who])));
    }
    // Lifted isn't immune: the next complaint suppresses it again.
    complain("n5", "prov-2", "x@d.example");
    assert!(refused("x@d.example"));
    // A reason this build doesn't know is an admin's call.
    store.put_test_suppression("a", "z@d.example", SuppressionReason::Unknown);
    assert!(matches!(
        lift("z@d.example", LiftBy::Owner),
        SuppressionLift::AdminOnly
    ));
    let _ = std::fs::remove_file(&path);
}
